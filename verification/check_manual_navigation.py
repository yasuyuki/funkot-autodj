"""Check a bounded Engine protocol model and retain its counterexamples."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import resource
import signal
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.request

TLC_SHA256 = "936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88"
TLC_URL = "https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar"
SOURCES = ("funkot-core/src/engine.rs", "funkot-core/src/lib.rs",
           "funkot-core/src/manual_navigation.rs", "verification/manual_navigation.rs",
           "verification/manual_navigation/ManualNavigation.tla",
           "verification/manual_navigation/ManualNavigation.cfg",
           "verification/manual_navigation/StableNavigation.cfg",
           "verification/check_manual_navigation.py")


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def source_revision(root):
    try:
        revision = subprocess.check_output(["git", "-C", str(root), "rev-parse", "--verify",
                                            "HEAD^{commit}"], text=True).strip()
    except subprocess.CalledProcessError as error:
        raise RuntimeError("cannot resolve source HEAD commit") from error
    if re.fullmatch(r"(?:[0-9a-f]{40}|[0-9a-f]{64})", revision) is None:
        raise RuntimeError("invalid source revision")
    try:
        dirty = subprocess.check_output(["git", "-C", str(root), "status", "--porcelain",
                                         "--untracked-files=normal"], text=True)
    except subprocess.CalledProcessError as error:
        raise RuntimeError("cannot inspect source status") from error
    if dirty:
        raise RuntimeError("source checkout is dirty; commit owned changes before verification")
    return revision


def run_tlc(tree, out, java, jar, label, cfg, started, violation=None, module="manual_navigation/ManualNavigation"):
    remaining = 15 * 60 - (time.monotonic() - started)
    if remaining <= 0:
        raise RuntimeError(label + ": total verification deadline exceeded")
    model = Path(module)
    directory = tree / "verification" / model.parent
    config = directory / (label + ".cfg")
    config.write_text(cfg)
    command = [java, "-XX:MaxRAM=8g", "-XX:+UseParallelGC", "-cp", str(jar), "tlc2.TLC",
               "-workers", "auto" if violation is None else "1", "-seed", "0", "-fp", "0", "-config", config.name,
               "-metadir", str(tree / ("states-" + label)), model.name + ".tla"]
    log_path = out / (label + ".log")
    with log_path.open("w") as log:
        process = subprocess.Popen(command, cwd=directory, stdout=log, stderr=subprocess.STDOUT,
                                   start_new_session=True)
        try:
            status = process.wait(timeout=remaining)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
            raise RuntimeError(label + ": total verification deadline exceeded")
    if time.monotonic() - started > 15 * 60:
        raise RuntimeError(label + ": total verification deadline exceeded")
    log = log_path.read_text()
    counts = re.findall(r"([\d,]+) states generated, ([\d,]+) distinct states found, ([\d,]+) states left on queue", log)
    if not counts:
        raise RuntimeError(label + ": TLC produced no state counts")
    generated, distinct, pending = (int(value.replace(",", "")) for value in counts[-1])
    if not (generated >= distinct > 0):
        raise RuntimeError(label + ": invalid state counts")
    if violation is None:
        if status != 0 or pending != 0 or "Model checking completed. No error has been found." not in log:
            raise RuntimeError(label + ": TLC did not finish the complete safety and liveness check")
    else:
        expected_exit = 13 if violation == "Temporal properties were violated" else 12
        if status != expected_exit or violation not in log or "State 1:" not in log:
            raise RuntimeError(label + ": missing the required checked counterexample")
    print(label + (" PASS" if violation is None else " EXPECTED_FAIL"), flush=True)
    return {"status": "PASS" if violation is None else "EXPECTED_FAIL", "exit_code": status,
            "generated": generated, "distinct": distinct, "pending": pending}


# Rules that the product breaks today, as module: (constant that repairs it, rules).
# A fix flips the constant in its configuration and removes the entry.
KNOWN_FINDINGS = {}


def replaced(cfg, old, new):
    if cfg.count(old) != 1:
        raise RuntimeError("configuration edit no longer matches: " + old)
    return cfg.replace(old, new)


def check_hand_off(tree, out, java, jar, started):
    result = {"holds": {}, "known_findings": {}, "repaired": {}, "sensitivity": {}}
    repaired = {}
    for module, (constant, broken) in KNOWN_FINDINGS.items():
        name = module.split("/")[0]
        cfg = (tree / ("verification/" + module + ".cfg")).read_text()
        rules = re.search(r"INVARIANTS (.*)", cfg).group(0)
        holding = " ".join(word for word in rules.split() if word not in broken)
        result["holds"][name] = run_tlc(tree, out, java, jar, name + "-holds",
                                        replaced(cfg, rules, holding), started, module=module)
        for rule in broken:
            result["known_findings"][rule] = run_tlc(
                tree, out, java, jar, name + "-" + rule, replaced(cfg, rules, "INVARIANTS " + rule),
                started, "Invariant " + rule + " is violated", module=module)
        repaired[module] = replaced(cfg, constant + " = FALSE", constant + " = TRUE")
        result["repaired"][name] = run_tlc(tree, out, java, jar, name + "-repaired",
                                           repaired[module], started, module=module)
    handoff = "auto_handoff/AutoHandoff"
    if handoff not in KNOWN_FINDINGS:
        repaired[handoff] = (tree / ("verification/" + handoff + ".cfg")).read_text()
        result["holds"]["auto_handoff"] = run_tlc(tree, out, java, jar, "auto_handoff-holds", repaired[handoff],
                                                  started, module=handoff)
    slots = "preparation_slots/PreparationSlots"
    slots_cfg = (tree / ("verification/" + slots + ".cfg")).read_text()
    result["holds"]["preparation_slots"] = run_tlc(tree, out, java, jar, "slots-holds", slots_cfg, started,
                                                   module=slots)
    forward = replaced(slots_cfg, "Histories = {TRUE, FALSE}", "Histories = {FALSE}")
    refill = replaced(slots_cfg, re.search(r"INVARIANTS (.*)", slots_cfg).group(0), "INVARIANTS NextSlotIsRefilled")
    plans = replaced(repaired[handoff], re.search(r"INVARIANTS (.*)", repaired[handoff]).group(0),
                     "INVARIANTS FadePlansRemainingBars")
    for label, module, cfg, constant, rule in (
        ("solo_start_keeps_wait_49", handoff, repaired[handoff], "ClearOnSoloStart", "WaitBelongsToThisOutro"),
        ("solo_decision_forgotten_50", handoff, repaired[handoff], "KeepSoloDecision", "FadeStartsOnBar"),
        ("freeze_loses_wait_51", handoff, repaired[handoff], "RestoreWait", "FadeStartsOnBar"),
        ("upgrade_skips_wait_103", handoff, repaired[handoff], "WaitAfterUpgrade", "FadeStartsOnBar"),
        ("upgrade_plans_whole_outro_103", handoff, plans, "WaitAfterUpgrade", "FadePlansRemainingBars"),
        ("surplus_discarded_102", slots, slots_cfg, "QueueSurplus", "NoPreparedTrackDiscarded"),
        ("surplus_starves_next_102", slots, refill, "QueueSurplus", "NextSlotIsRefilled"),
        ("forward_keeps_loan", slots, forward, "ForwardReturnsLoan", "NoPreparedTrackDiscarded"),
    ):
        result["sensitivity"][label] = run_tlc(
            tree, out, java, jar, label, replaced(cfg, constant + " = TRUE", constant + " = FALSE"),
            started, "Invariant " + rule + " is violated", module=module)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model", choices=("navigation", "first-live", "hand-off"), default="navigation")
    parser.add_argument("--setup", action="store_true", help="download the fixed TLC jar and check its hash")
    parser.add_argument("--jar", type=Path, default=Path(os.environ.get("XDG_CACHE_HOME", Path.home() / ".cache")) / "funkot-verification/tla2tools-1.7.4.jar")
    parser.add_argument("--java", default="java", help="Java 21 executable")
    parser.add_argument("--output", type=Path, help="new or empty evidence directory")
    args = parser.parse_args()
    if args.setup:
        args.jar.parent.mkdir(parents=True, exist_ok=True)
        if not args.jar.exists():
            with tempfile.NamedTemporaryFile(dir=args.jar.parent, delete=False) as temporary:
                temporary_path = Path(temporary.name)
                with urllib.request.urlopen(TLC_URL) as response:
                    temporary.write(response.read())
            if sha256(temporary_path) != TLC_SHA256:
                raise RuntimeError("downloaded TLC jar does not match the fixed hash")
            temporary_path.replace(args.jar)
        if sha256(args.jar) != TLC_SHA256:
            raise RuntimeError("TLC jar does not match the fixed hash")
        print("TLC 1.7.4 ready")
        return 0
    root = Path(__file__).resolve().parents[1]
    out = args.output or Path(tempfile.mkdtemp(prefix="manual-navigation-proof-"))
    out.mkdir(parents=True, exist_ok=True)
    if any(out.iterdir()):
        parser.error("evidence directory is not empty; prior evidence is unchanged and no proof ran")
    summary = {"status": "FAIL", "protocol": args.model}
    summary_path = out / "summary.json"
    summary_path.write_text(json.dumps(summary) + "\n")
    started = time.monotonic()
    try:
        revision = source_revision(root)
        summary["revision"] = revision
        jar = args.jar.resolve(strict=True)
        if sha256(jar) != TLC_SHA256:
            raise RuntimeError("TLC jar does not match the fixed hash")
        java_version = subprocess.check_output([args.java, "-version"], stderr=subprocess.STDOUT, text=True)
        if re.search(r'version "21[.\"]', java_version) is None:
            raise RuntimeError("Java 21 is required")
        summary["tools"] = {"tlc": "1.7.4", "jar_sha256": TLC_SHA256,
                            "java": java_version.splitlines()[0]}
        with tempfile.TemporaryDirectory(prefix="manual-navigation-source-") as temporary:
            tree = Path(temporary)
            archive = subprocess.Popen(["git", "-C", str(root), "archive", "--format=tar", revision], stdout=subprocess.PIPE)
            with tarfile.open(fileobj=archive.stdout, mode="r|") as source:
                source.extractall(tree, filter="data")
            if archive.wait() != 0:
                raise RuntimeError("cannot archive the resolved source commit")
            sources = SOURCES
            if args.model == "first-live":
                sources = ("funkot-core/src/engine.rs", "funkot-core/src/lib.rs",
                           "funkot-core/src/first_live.rs", "verification/first_live.rs",
                           "verification/first_live_mutations.py",
                           "verification/first_live/FirstLive.tla",
                           "verification/first_live/FirstLive.cfg",
                           "verification/first_live/FirstLiveStable.cfg",
                           "verification/first_live/FirstLiveRobust.cfg",
                           "verification/first_live/FirstLiveTransport.cfg",
                           "verification/check_manual_navigation.py")
            elif args.model == "hand-off":
                sources = ("funkot-core/src/engine.rs", "funkot-core/src/lib.rs",
                           "verification/auto_handoff/AutoHandoff.tla",
                           "verification/auto_handoff/AutoHandoff.cfg",
                           "verification/preparation_slots/PreparationSlots.tla",
                           "verification/preparation_slots/PreparationSlots.cfg",
                           "verification/check_manual_navigation.py")
            summary["sources"] = {name: sha256(tree / name) for name in sources}
            if args.model == "navigation":
                cfg = (tree / "verification/manual_navigation/ManualNavigation.cfg").read_text()
                summary["model"] = run_tlc(tree, out, args.java, jar, "baseline", cfg, started)
                stable_cfg = (tree / "verification/manual_navigation/StableNavigation.cfg").read_text()
                summary["stable_adoption"] = run_tlc(tree, out, args.java, jar, "stable", stable_cfg, started)
                summary["sensitivity"] = {}
                for label, constant, violation in (
                    ("generation", "CheckGeneration", "Invariant GenerationSafe is violated"),
                    ("start_frame", "CheckTiming", "Invariant ExactFrameSafe is violated"),
                    ("deadline", "CheckDeadline", "Temporal properties were violated"),
                    ("history_rollover", "CancelHistory", "Invariant AcceptedTargetSafe is violated"),
                    ("upgrade_replan", "ReplanUpgrade", "Invariant RequestSurvivesUpgrade is violated"),
                ):
                    anchor = constant + " = TRUE"
                    if cfg.count(anchor) != 1:
                        raise RuntimeError(label + ": sensitivity edit no longer matches")
                    mutation_cfg = stable_cfg if label == "deadline" else cfg
                    mutated = mutation_cfg.replace(anchor, constant + " = FALSE")
                    summary["sensitivity"][label] = run_tlc(tree, out, args.java, jar, label, mutated,
                                                           started, violation)
            elif args.model == "hand-off":
                summary.update(check_hand_off(tree, out, args.java, jar, started))
            else:
                configs = {name: (tree / ("verification/first_live/" + filename)).read_text()
                           for name, filename in (("model", "FirstLive.cfg"),
                                                  ("stable_resolution", "FirstLiveStable.cfg"),
                                                  ("robustness", "FirstLiveRobust.cfg"))}
                for name, cfg in configs.items():
                    summary[name] = run_tlc(tree, out, args.java, jar, name, cfg, started,
                                            module="first_live/FirstLive")
                summary["sensitivity"] = {}
                for label, base, constant, violation in (
                    ("receiver", "model", "CheckReceiver", "Invariant NoRetiredReceiverEffect is violated"),
                    ("failed_permit", "model", "HoldFailedPermit", "Invariant NoPrematurePermitRelease is violated"),
                    ("terminal_identity", "model", "KeepTerminal", "Invariant TerminalIdentitySafe is violated"),
                    ("bridge_failure", "model", "ReportBridge", "Invariant TerminalIdentitySafe is violated"),
                    ("failure_resolution", "stable_resolution", "EndFailedPreview", "Temporal properties were violated"),
                    ("upgrade_stage", "robustness", "CheckUpgradeStage", "Invariant UpgradeSafe is violated"),
                    ("bridge_extends", "robustness", "CheckBridgeExtends", "Invariant UpgradeSafe is violated"),
                    ("occurrence", "robustness", "CheckOccurrence", "Invariant UpgradeSafe is violated"),
                ):
                    cfg = configs[base]
                    anchor = constant + " = TRUE"
                    if cfg.count(anchor) != 1:
                        raise RuntimeError(label + ": sensitivity edit no longer matches")
                    summary["sensitivity"][label] = run_tlc(
                        tree, out, args.java, jar, label, cfg.replace(anchor, constant + " = FALSE"),
                        started, violation, module="first_live/FirstLive")
                transport_cfg = (tree / "verification/first_live/FirstLiveTransport.cfg").read_text()
                summary["transport_assumptions"] = {}
                for label, kind, violation in (
                    ("duplicate_ready", "ReadyDuplicate", "Invariant BufferedPcmUnique is violated"),
                    ("duplicate_failure", "FailureDuplicate", "Invariant PermitCreditBound is violated"),
                    ("early_exhausted", "EarlyExhausted", "Invariant NoPrematureFinish is violated"),
                ):
                    anchor = 'FaultKind = "ReadyDuplicate"'
                    if transport_cfg.count(anchor) != 1:
                        raise RuntimeError(label + ": transport diagnostic no longer matches")
                    cfg = transport_cfg.replace(anchor, 'FaultKind = "' + kind + '"')
                    result = run_tlc(tree, out, args.java, jar, label, cfg, started, violation,
                                     module="first_live/FirstLive")
                    result["classification"] = "unsupported transport input"
                    summary["transport_assumptions"][label] = result
            summary["status"] = "PASS"
    except (OSError, RuntimeError, ValueError, subprocess.CalledProcessError, tarfile.TarError) as error:
        summary["error"] = str(error)
    summary.update(wall_seconds=round(time.monotonic() - started, 3),
                   peak_child_bytes=resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss * 1024)
    summary_path.write_text(json.dumps(summary, indent=2) + "\n")
    print(json.dumps(summary, indent=2))
    return 0 if summary["status"] == "PASS" else 1


if __name__ == "__main__":
    sys.exit(main())
