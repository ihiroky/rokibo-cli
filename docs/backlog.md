# 備忘

## 本家へのPR: 感度計算の桁あふれ修正

- 状態: 保留。開発が落ち着いてから検討する（2027-01-01）
- 提出先: `cormoran/zmk-module-runtime-input-processor` の `main`
- 内容: `scale_val()` が倍率と積を16bitに切り詰め、大きな移動量で向きが反転する（300 × 151/100 が -202 になる）
- 元の変更: ihiroky/zmk-module-runtime-input-processor#4（2027-01-01 にマージ、修正のコミットは `1767f35`）
- 出す前に行うこと
  - 本家の `main` に同じコードが残っているか確認する（2027-01-01 時点では残っていた）
  - 実機確認は済み（2027-01-01、IPS 付きドングル）
  - 本家の `main` からブランチを作り、この修正のコミットだけを取り込む。フォークには Rokibo 固有の変更も含まれる
  - 説明文を英語で書く

## Custom Settings の本家の更新を取り込む

- 状態: 保留（2027-01-01）
- フォーク `ihiroky/zmk-feature-custom-settings` の `rokibo` ブランチは、本家の `c6a7fef` を基準にしている。本家の `main` はその後、保存処理と配列を大きく書き換えた（#63、#64）
- フォークで直したコンボの読み込みの問題は、本家でも修正済みである。取り込むときに重複を外す

## 右側が未接続のときの設定の初期化

- 状態: CLI は対応済み（2027-01-02）。ファームウェアと Studio は未対応
- CLI の `reset` は、実行前に右側の接続を確かめ、未接続なら何も変更しない
- ドングルから初期化したとき、右側が未接続でも成功になり、センサーの設定が残る。Studio は、初期化後にセンサーを読めないと警告する
- 途中で失敗を返すと後の初期化処理が呼ばれないため、呼び出しの順序から見直す

## CLI: 標準入力と常駐プロセス

- 状態: 別途検討する（2027-01-02）
- **標準入力**: `macro` で入れる `-`（1行1項目で読む）は、ほかのサブコマンドでも使える。読み込みは共通の処理として作っておき、`combo`、`behavior` などへ広げるかを検討する
- **常駐プロセス**: agent のような別プロセスを一定時間だけ起動したままにし、各コマンドがそこを介してキーボードとやり取りする案
  - 期待できること: 接続と動作名の取得を毎回行わずに済む。パイプでつないだコマンドどうしがポートを取り合わない
  - 検討すること: 起動と終了の条件、ロックの解除が続く時間への影響、プロセス間通信の方法とアクセス権、Studio がポートを使うときの解放、CLI の版が変わったときの扱い

## フォークの CI: Web UI の公開に失敗する

- 状態: 対応済み（2027-01-02）
- フォークには GitHub Pages と Cloudflare の設定がないので、`Test and Build Web UI` の公開用ジョブ（`release`、`preview`）が失敗する。本家でだけ動かすように変える
- PR: ihiroky/zmk-feature-runtime-macro#2、ihiroky/zmk-feature-runtime-combo#3、ihiroky/zmk-feature-custom-settings#4、ihiroky/zmk-driver-pmw3610-with-custom-studio-rpc#4。`zmk-module-runtime-input-processor` は対応済み（`925ee4a`）
- `zmk-feature-custom-settings` の `main` は本家の写しなので直していない。本家の更新を取り込んで `main` に push すると `release` が失敗する

## Bluetooth のモジュールの本家の更新を取り込む

- 状態: 本家の対応待ち（2027-01-02）
- 本家では、プロファイル名の保存を Custom Settings に移す変更が提案されている（cormoran/zmk-module-ble-management#7、未マージ）。フォークで行う名前の修正と重なる
- 取り込む前に確認すること: 書き込み権限、空いている保存枠の判定、保存済みの名前の移行。詳細は [bluetooth-lock-design.md](bluetooth-lock-design.md) の「上流を取り込むときの備え」
