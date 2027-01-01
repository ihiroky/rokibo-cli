# rokibo

Rokibo の設定を、USB 接続したコマンドラインから参照・変更します。
現在の対象は、カーソル感度、スクロール倍率、ボールでスクロールするレイヤーです。

## インストール

Rust が必要です。

```sh
cargo install --path .
```

## 使い方

右側 central またはドングルを USB で接続し、Studio を開いている場合は切断しておきます。

```sh
rokibo info
rokibo get
rokibo get trackball.sensitivity --json
rokibo set trackball.sensitivity=1.5 trackball.scroll_layers=5,6
rokibo set --wait-unlock trackball.scroll_scale=3/2
```

- 参照は Studio がロックされていても使えます。変更にはロックの解除が必要です（`Tab`、`Backspace` の順に押したまま `C` または `,`）。
- 1回の `set` に書いた設定は、まとめて保存します。1つでも失敗したら、どれも変更しません。
- ほかのアプリの保存していない変更が機器に残っていると、`set` は何も変更せずに終わります。`--discard-unsaved` を付けると、残っている変更を破棄してから保存します。
- `get` の出力は、そのまま `set` の引数に使えます。
- `--json` では、倍率を数値、レイヤーを番号の配列で出力します。`1/3` のように小数で表し切れない倍率は近似値になります。
- 設定は接続した機器に保存します。右側 central とドングルの値は別々です。

変更には、`rokibo__trackball` の `Apply` に対応したファームウェア（[zmk-config-rokibo_rev2#45](https://github.com/ihiroky/zmk-config-rokibo_rev2/pull/45) 以降）が必要です。それより古いファームウェアでは、スクロールレイヤーの参照だけに対応します。

終了コードは `rokibo --help` を参照してください。

## 開発

`proto/` は各モジュールからの写しです。`zmk-config-rokibo_rev2` の west ワークスペースを更新したあと、次のコマンドで取り込みます。

```sh
scripts/sync-proto.sh ../zmk-config-rokibo_rev2
```

設計は [docs/rpc-design.md](docs/rpc-design.md) にあります。

## ライセンス

[MIT](LICENSE) です。`proto/` の各ファイルには、同じディレクトリの `LICENSE` を適用します。
