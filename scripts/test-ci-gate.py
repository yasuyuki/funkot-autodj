#!/usr/bin/env python3
"""Execute the workflow's gate against fresh and old synthetic Git history."""
import os
from pathlib import Path
import re
import subprocess
import tempfile
import textwrap
import unittest

WORKFLOW = Path(__file__).resolve().parents[1] / '.github/workflows/ci.yml'


class ScheduleGate(unittest.TestCase):
    def test_schedule_age_and_manual_audit_selection(self):
        workflow = WORKFLOW.read_text()
        gate = workflow.split('  gate:', 1)[1].split('  workspace-tests:', 1)[0]
        script = textwrap.dedent(re.search(r'        run: \|\n((?:          .*\n|\n)+)', gate)[1])
        for old in (False, True):
            with tempfile.TemporaryDirectory() as scratch:
                root = Path(scratch)
                subprocess.run(['git', 'init', '-q', '-b', 'master', str(root)], check=True)
                env = os.environ.copy()
                if old:
                    env.update(GIT_AUTHOR_DATE='2000-01-01T00:00:00Z', GIT_COMMITTER_DATE='2000-01-01T00:00:00Z')
                subprocess.run(['git', '-c', 'user.name=CI test', '-c', 'user.email=ci@example.invalid',
                                'commit', '-q', '--allow-empty', '-m', 'synthetic history'], cwd=root, env=env, check=True)
                for event, audit_only in (('push', ''), ('pull_request', ''),
                                          ('workflow_dispatch', 'true'),
                                          ('workflow_dispatch', 'false'), ('schedule', '')):
                    with self.subTest(old=old, event=event, audit_only=audit_only):
                        output = root / 'output'
                        output.write_text('')
                        env['GITHUB_OUTPUT'] = str(output)
                        subprocess.run(['bash', '-eu', '-c', script.replace('${{ github.event_name }}', event).replace('${{ inputs.audit_only }}', audit_only)],
                                       cwd=root, env=env, check=True)
                        skip = (old and event == 'schedule') or (event == 'workflow_dispatch' and audit_only == 'true')
                        expected = 'false' if skip else 'true'
                        self.assertEqual(output.read_text().strip(), f'run={expected}')

    def test_audit_is_independent_and_heavy_jobs_remain_gated(self):
        workflow = WORKFLOW.read_text()
        jobs = dict(re.findall(r'^  ([\w-]+):\n(.*?)(?=^  [\w-]+:|\Z)',
                               workflow.split('jobs:\n', 1)[1], re.M | re.S))
        audit = jobs['dependency-policy']
        self.assertNotRegex(audit, r'(?m)^    (needs|if):')
        self.assertIn('command-arguments: advisories licenses sources', audit)
        self.assertIn('arguments: --locked', audit)
        self.assertNotIn('continue-on-error', audit)
        self.assertNotRegex(audit, r'cargo (build|test)|dev\.sh|cross-build')
        self.assertIn('python3 scripts/test-ci-gate.py', audit)
        for name in ('workspace-tests', 'source-attribution', 'engine-mutations', 'test', 'windows-cache', 'package'):
            self.assertIn("needs.gate.outputs.run == 'true'", jobs[name])
            self.assertRegex(jobs[name], r'needs: \[gate[,\]]')
        self.assertIn('dependency-policy]', jobs['package'])
        self.assertIn("github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')", jobs['release'])
        self.assertIn('needs: [package]', jobs['release'])
        self.assertRegex(workflow, r'audit_only:\n(?:.*\n)*?        type: boolean\n        default: true')

    def test_ci_and_docker_rust_versions_agree(self):
        root = WORKFLOW.parents[2]
        toolchain = (root / 'rust-toolchain.toml').read_text()
        match = re.search(r'(?m)^channel\s*=\s*"(\d+\.\d+\.\d+)"\s*$', toolchain)
        self.assertIsNotNone(match, 'rust-toolchain.toml must pin an exact X.Y.Z channel')
        version = match[1]
        dockerfiles = sorted(root.glob('Dockerfile*')) + [root / 'verification/Dockerfile']
        self.assertTrue(dockerfiles)
        for dockerfile in dockerfiles:
            with self.subTest(file=str(dockerfile.relative_to(root))):
                versions = re.findall(r'^FROM rust:([0-9.]+)-', dockerfile.read_text(), re.M)
                self.assertEqual(versions, [version])
        workflow = WORKFLOW.read_text()
        self.assertNotIn('RUST_VERSION', workflow)
        gate = workflow.split('  gate:', 1)[1].split('  workspace-tests:', 1)[0]
        self.assertIn('rust-toolchain.toml', gate)
        toolchains = re.findall(r'toolchain:\s*"([^"]+)"', workflow)
        self.assertGreaterEqual(len(toolchains), 3)
        self.assertEqual(set(toolchains), {'${{ needs.gate.outputs.rust }}'})


class AndroidBuildInvariants(unittest.TestCase):
    def test_android_dockerfile_and_cross_build_invariants(self):
        root = WORKFLOW.parents[2]
        dockerfile_lines = [
            line for line in (root / 'Dockerfile.android').read_text(encoding='utf-8').splitlines()
            if not line.lstrip().startswith('#')
        ]
        dockerfile = '\n'.join(dockerfile_lines)
        cross_build_lines = [
            line for line in (root / 'cross-build.sh').read_text(encoding='utf-8').splitlines()
            if not line.lstrip().startswith('#')
        ]
        cross_build = '\n'.join(cross_build_lines)

        api_match = re.search(r'^ENV\s+ANDROID_API=(\d+)\s*$', dockerfile, re.M)
        self.assertIsNotNone(api_match, 'libaaudio.so requires Android API >= 26 in Dockerfile.android')
        api_level = int(api_match.group(1))
        self.assertGreaterEqual(api_level, 26, 'libaaudio.so requires Android API >= 26 in Dockerfile.android')
        self.assertIn(
            f'aarch64-linux-android{api_level}-clang',
            dockerfile,
            f'Dockerfile.android linker/CC must use aarch64-linux-android{api_level}-clang matching ANDROID_API',
        )
        self.assertIn(
            f'aarch64-linux-android{api_level}-clang++',
            dockerfile,
            f'Dockerfile.android CXX must use aarch64-linux-android{api_level}-clang++ matching ANDROID_API',
        )

        self.assertRegex(
            dockerfile,
            r'CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS="[^"]*-Wl,-z,max-page-size=16384[^"]*"',
            'Android 15+ requires 16 KB page alignment; keep -Wl,-z,max-page-size=16384 in Dockerfile.android',
        )
        self.assertRegex(
            dockerfile,
            r'BINDGEN_EXTRA_CLANG_ARGS_aarch64_linux_android="[^"]*--sysroot=\$NDK_SYSROOT[^"]*"',
            'NDK lacks libclang.so; keep host libclang + --sysroot=$NDK_SYSROOT in Dockerfile.android',
        )
        self.assertRegex(
            dockerfile,
            r'(?m)^ENV\s+LIBCLANG_PATH=',
            'NDK lacks libclang.so; keep host libclang + --sysroot=$NDK_SYSROOT in Dockerfile.android',
        )
        self.assertRegex(
            cross_build,
            r'(?m)^\s*cp\s+.*libc\+\+_shared\.so',
            'cc links c++_shared; cross-build.sh must bundle libc++_shared.so',
        )


if __name__ == '__main__':
    unittest.main()
