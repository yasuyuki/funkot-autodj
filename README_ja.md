# funkot-autodj

[English](README.md) | 日本語 | [Bahasa Indonesia](README_id.md)

インドネシアのダンスミュージック Funkot 専用の自動DJ再生ツール。
プレイリストを渡すと、各曲のイントロ/アウトロを解析し、DJ式のクロスフェードで
途切れなくBGM再生する。

## Funkot 前提仕様

- 基準BPMは180。178や181など僅かにずれる曲はタイムストレッチで合わせる
- イントロ/アウトロはつなぎ用の固定マシンリズム。イントロは16/32/48/64/80/96小節。
  アウトロは2つの数値を区別する: **構造境界**(曲が実際に落ちる位置)は16/32/64小節、
  十分な利用可能区間がある場合、遷移に使う**トリガ値**はその構造境界の16小節手前に置き、
  末尾から32/48/80小節になる。短い曲ではトリガを利用可能区間へ制限する。
  遷移の長さは16小節なので、
  **つなぎ終えた時点がちょうどアウトロの開始点**になる
  (アウトロ直前の16小節を使い、アウトロ自体には重ねない)。
  曲中のBPMは不定・可変のため、解析は曲の先頭と末尾だけを使う
- 再生はデフォルトで10%加速(198 BPM)。デフォルトは音程維持、オプションで
  ピッチ上昇(ターンテーブル式)も選択可。加速率も変更可

## つなぎの手順

基準は**次曲のイントロ終了（メイン開始）T0**。遷移全長は既定で16小節
（`2 × fade_bars + MAIN_GAP_BARS`）。両曲が聞こえる重なりはフェード区間の8小節のみ。

1. T0−16小節: 次曲を再生開始（ハイパス約300Hz、音量0）。4小節かけて線形フェードイン
2. T0−12小節: 次曲フェードイン完了と同時にハイパスを前曲へ切替。前曲の4小節フェードアウト開始
3. T0−8小節: 前曲音量0 → 直後に前デッキを破棄（以降再生しない）
4. T0: 次曲メイン開始
5. 長いイントロは `skip = intro − 16` で途中から入る。アウトロ側のつなぎ位置は
   「中域エネルギーの完全ドロップ」から16小節逆算（実曲では概ね末尾−48小節。
   64は過剰、完全ドロップ直撃の32は過少）

`F` やイントロ/アウトロが短いときはフェードを縮めて同じ形を維持する。

## 使い方

```sh
# ファイルを直接並べる
funkot-autodj track1.flac track2.mp3 track3.m4a

# プレイリストファイル(1行1パス、#コメント可、m3u互換)
funkot-autodj -l playlist.txt

# 主なオプション
funkot-autodj -l playlist.txt \
    --rate 1.10        # 加速率(デフォルト1.10 = 198BPM)
    --pitch-shift      # 音程維持せず加速分ピッチを上げる
    --fade-bars 4      # フェード長(小節)
    --highpass-hz 300  # つなぎ用MID/HIGHパスのハイパス周波数
    --random           # ランダム再生(周回ごとに再シャッフル)
    --no-loop          # 一巡したら終了(デフォルトは無限ループ)
    --no-gain          # RMS音量正規化を無効化
    --cache-dir DIR    # 解析キャッシュの保存先
    --purge-auto-cache # 手動フラグなしのキャッシュを削除(手動ありは自動欄をクリア)
    --fill-missing-cache # 欠落/`needs_reanalysis`のみ再計算して終了
    --sample-rate HZ   # 出力サンプリングレート(ライブはデバイス既定、--render時は44100)
    --render out.wav   # 再生せずWAVに書き出し(聴感テスト用、暗黙で--no-loop)
    --wav-format f32   # オフラインWAV形式: f32(既定) / s24 / s16
    --transition-clip-seconds 60  # つなぎ窓の長さ(クリップ出力と--transitions-only共通、0で無効)
    --transitions-only # 開発用: つなぎ窓だけ再生(クリップと同じ条件)。--render時はOUT.wavへ書き出し
```

`--render` の既定出力は **32-bit float WAV**（内部 f32 ミックスバスをクランプせず書き出し）。
整数 PCM が必要なときだけ `--wav-format s24` または `s16`（いずれも TPDF dither 付き）。
書き出し完了時にピークレベルと `|x|>1` のサンプル/フレーム数を表示する（リミッタは掛けない）。

2曲以上かつ `--transition-clip-seconds > 0`（既定60）のとき、各つなぎ窓は
`TransitionStarted` の8小節前から始まる。`--render` 時はミックスの横に個別クリップも出す。
`--transitions-only` はその同じ窓だけをライブ再生する（それ以外は無音）。
`--render` と併用すると `OUT.wav` に同じ窓を連結して書き出す。
まとめて止めるときは `--transition-clip-seconds 0`。

`--render` 時はローダー(次曲のデコード・解析・ストレッチ)が追いつけるよう
既定で最大10倍速にペースする。CI / バッチでは前準備を並列化できる:

```sh
# 最速オフライン（解析・ストレッチ結果は単スレッドと同じ。壁時計だけ短縮）
./dev.sh cargo run -p funkot-cli --release -- \
  -l playlist.txt --render out.wav --wav-format f32 --ci-fast

# 同等の明示指定: --no-loop --render-speed 0 --jobs 0（0 = 全CPU）
./dev.sh cargo run -p funkot-cli --release -- \
  -l playlist.txt --render out.wav --jobs 0 --render-speed 0 --no-loop
```

解析ゴールデン用の最小フィクスチャ生成（フルミックスは作らない）:

```sh
./dev.sh cargo run -p funkot-cli --release -- \
  --gen-test-fixtures funkot-core/tests/fixtures
./dev.sh cargo test -p funkot-core --release --test analysis_golden
```

ライブ再生中の操作:
- **Enter** — 一時停止 / 再開
- **左カーソル** — スキップ / 巻き戻し（500ms以内の連続押し）:
  - 1回: その曲の通常開始位置へトランジション
  - 2回: 前の曲の通常開始位置へトランジション
  - 3回: 前の曲のイントロへ直ちにジャンプ
- **右カーソル** — 送り（500ms以内の連続押し）:
  - 1回: 次の曲の通常開始位置へトランジション
  - 2回: 次の曲のイントロへ直ちにジャンプ
- **Ctrl+C** / kill — 終了

ナビ時のトランジションは再生位置付近のBPMを推定し、Funkot帯
（元音源換算 172–188 BPM）なら次の小節頭から通常のDJトランジション、
そうでなければ単純な線形クロスフェード（ハイパス / 位相ロックなし）を使う。

対応形式: MP3 / AAC(m4a) / ALAC(m4a) / FLAC / Ogg Vorbis / WAV。`ffmpeg` が PATH に
あれば、それ以外の形式（Opus / WMA / AIFF / APE 等）もその場で FLAC へ変換して
読み込む（変換結果はキャッシュされる）。変換物は使い捨てで、曲の正体（content
hash・キャッシュ・ラベル）は常に元ファイルのまま。

## 解析キャッシュ

初回再生前に各曲の先頭・末尾のみを解析し、結果をファイル内容のハッシュを
キーにしたJSONとして `--cache-dir` に保存する。イントロ/アウトロ小節数の
自動推定が外れた曲は、JSONの `intro_bars` / `outro_bars` を手で書き換え、
対応する `intro_bars_manual` / `outro_bars_manual` を `true` にすること
（既定は `false`。手動フラグがあると `--purge-auto-cache` や再解析でも
その小節数は保持される）。
自動の構造候補は最短16小節。手動の8小節指定は保持する。
両端が低信頼なら、両区間と16小節のリードが収まる16/32/64の最大値を使う。
収まる候補がなければ低信頼のままとし、トリガを利用可能区間へ制限する。
矛盾する高信頼の区間も低信頼へ戻す。側別フラグ
`intro_bars_low_confidence` / `outro_bars_low_confidence` も記録される。
両側が高信頼なら `intro < outro` もそのまま保持する（短いイントロ曲向け。
低信頼側だけ従来どおり保守的に補正する）。
`outro_bars` だけ変えるときは `outro_start` も
`total_frames − outro_bars × bar_len` に合わせて更新すること（読込時は再計算しない）。
キャッシュは版番号で識別する（現行は v16）。読めるv15は新しいテンポ探索で再解析する。
手動イントロ・トリガ・構造境界、手動の8小節指定と明示解除は変換後も保持する。
再解析の保存に成功した場合だけv16になる。それ以前の版、未知の版、破損、
競合する手動アウトロ設定はエラーとして報告し、原本を保持する。書込み失敗時も旧データを保持する。

起動オプション:

- `--purge-auto-cache` — 両手動フラグが `false` のエントリを削除。少なくとも
  一方が `true` のエントリは手動小節数を残し、自動算出欄をクリアして
  `needs_reanalysis: true` を立てる
- `--fill-missing-cache` — キャッシュ欠落または `needs_reanalysis` の曲だけ
  再解析して終了（完全ヒットはスキップ）。再解析後に手動フラグ側の小節数は
  マージで保持される

```sh
funkot-autodj -l playlist.txt --purge-auto-cache --fill-missing-cache
```

## 構成

- `funkot-core` — 解析・ミックスエンジンのライブラリ。C ABI
  (staticlib/cdylib)を持ち、スマートフォンアプリ等への組み込みを想定。
  音声出力は持たず、ホストがサンプルをpullする設計
- `funkot-cli` — cpalで実時間再生する薄いCLI

## 組み込み (C ABI)

ヘッダは [`include/funkot.h`](include/funkot.h)。ビルド成果物は
`target/release/libfunkot_core.a`（staticlib）と
`target/release/libfunkot_core.so`（cdylib）。ホスト側が音声 I/O を持ち、
エンジンから interleaved stereo `f32` を pull する。

```c
FunkotOptions opt; funkot_options_default(&opt);
opt.loop_playlist = 0; opt.output_sample_rate = 48000;
FunkotEngine* e = funkot_engine_new(&opt, paths, n, err, sizeof err);
float buf[1024 * 2];
while (funkot_engine_render(e, buf, 1024) > 0) { /* play buf */ }
FunkotEvent ev; while (funkot_engine_poll_event(e, &ev)) { /* UI */ }
funkot_engine_free(e);
```

## 開発

セットアップ手順（英語）: [docs/development-setup.md](docs/development-setup.md)

Dockerコンテナ内でビルド・テストする。

```sh
./dev.sh cargo build --workspace
RUST_TEST_THREADS=1 ./dev.sh cargo test --workspace --release
./dev.sh cargo run -p funkot-cli -- -l testdata/playlist.txt --render /work/out.wav
```

### デバッグ用

- 各曲の再生開始時、解析キャッシュが既にあれば `intro_bars` / `outro_bars` / `bpm` を表示する。
  ライブ1曲目で解析が後から終わった場合も、キャッシュができ次第同じ行を出す。
- つなぎ区間だけ聴く（個別トランジションクリップと同じ切り出し条件。実機出力が必要 —
  Docker内だけでなくホストで実行）:

```sh
# ライブ: つなぎ窓だけ再生（既定60秒、各つなぎの8小節前から）
cargo run -p funkot-cli --release -- -l playlist.txt --transitions-only --no-loop

# 同じ窓をWAVへ連結（デバイス不要、Docker可）
./dev.sh cargo run -p funkot-cli --release -- \
  -l playlist.txt --render /work/transitions.wav --transitions-only
```

実機の音声出力を伴う確認だけはホスト側で `cargo run` する
(Linuxでは `libasound2-dev` と `pkg-config` が必要)。

聴感テスト用の合成Funkot風トラック生成とデモミックス:

```sh
./dev.sh sh -c "cargo run -p funkot-core --example gen_synth --features testutil --release -- testdata/synth"
./dev.sh sh -c "cargo run -p funkot-cli --release -- \
    testdata/synth/track_a_180_i16_o16.wav \
    testdata/synth/track_b_178_i32_o8.wav \
    testdata/synth/track_c_181_i64_o64.wav \
    --no-loop --render testdata/demo_mix.wav --cache-dir testdata/cache"
```

Signalsmith 窓長の診断用 A/B（本番は公式 120 ms/30 ms `preset_default` のまま）:

```sh
./dev.sh sh -c "cargo run -p funkot-core --example stretch_compare --release -- \
    /path/to/track.flac /work/testdata/stretch_ab --seconds 90"
```
