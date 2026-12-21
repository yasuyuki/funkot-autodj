# 開発指針と確認手順

- 遷移計画、marker、補正entry、手動・自動採用、loader・先頭プレビュー、または `verification/` を変更するときは、[形式検証skill](verification/SKILL.md)を読み、製品ソースとの同期と負例検出を確認する。
- ユーザー向け応答は日本語で書く。変更前後に `git status --short --ignored` を確認し、既存の未コミット変更を上書きせず自分が変更した管理対象ファイルだけをコミットする。
- 公開リポジトリのため、個人パス・ホスト名・IP・資格情報・実音源や、`HANDOFF.md`、`testdata/`、キャッシュ、WAV、`dist/`、`target*` をコミットしない。ignore 対象を消す前に [docs/local-data.md](docs/local-data.md) で再生成可否（`labels.tsv` / `survey.tsv` 等の保全対象）を確認する。
- 通常のビルド・テストは `./dev.sh cargo ...` で実行し、実デバイス再生だけホストの `cargo run` を使う。

## 必須確認

```sh
./dev.sh cargo test --workspace --release
./work.sh --self-check
```

- 依存追加・更新時は `./cross-build.sh android` を確認する。
- Windows 配布・`work.ps1` 変更時は `./cross-build.sh` の後に `pwsh.exe -File ./work.ps1 --self-check` を実行する。
- 解析、マーカー、遷移、フェード、ストレッチ、ナビゲーション変更時は、実音源がある環境で空 `--cache-dir` を使い `--ci-fast --wav-format f32` で `testdata/real_playlist_v20.txt` をレンダーし、`testdata/verify_mix_transitions/` を聴いてダウンビート・mod-4 小節頭・無音ドロップ・前曲残留がないことと、`intro_bars`/`outro_bars`/BPM・peak・`|x|>1` を記録する。実音源がない環境では未確認の事実を明記し、実音源確認済みと扱わない。
- 最後に `git diff --check` と差分を確認する。
