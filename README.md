# rokibo

Rokibo の設定を、USB 接続したコマンドラインから参照・変更します。
現在の対象は、カーソル感度、スクロール倍率、ボールでスクロールするレイヤー、ボールのセンサー（CPI、省電力）、IPS 付きドングルのディスプレイ、タッチパッド操作（スクロール、ズーム、スワイプ）、キーマップ、キー動作（Hold-Tap、Tap Dance、Mod-Morph）、コンボ、マクロ、Bluetooth の接続先です。すべての設定の初期化もできます。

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

- トラックボール、ディスプレイ、タッチパッド、コンボとマクロの共通設定、マクロの一覧、Bluetooth の接続先の参照は Studio がロックされていても使えます。変更と、センサー、キーマップ、キー動作、各コンボ、マクロの内容の参照にはロックの解除が必要です（`Tab`、`Backspace` の順に押したまま `C` または `,`）。
- 1回の `set` に書いた設定は、まとめて保存します。1つでも失敗したら、どれも変更しません。キーマップだけは例外です（[キーマップ](#キーマップ)）。
- ほかのアプリの保存していない変更が機器に残っていると、`set` は何も変更せずに終わります。`--discard-unsaved` を付けると、残っている変更を破棄してから保存します。
- `get` の出力は、そのまま `set` の引数に使えます。引数に `-` を書くと、標準入力の各行をその位置に書いたものとして読みます（[標準入力](#標準入力)）。
- `--json` では、倍率を数値、レイヤーを番号の配列で出力します。`1/3` のように小数で表し切れない倍率は近似値になります。
- 設定は接続した機器に保存します。右側 central とドングルの値は別々です。センサーの設定だけは、どちらにつないでも右側に保存します。

トラックボールの変更には、`rokibo__trackball` の `Apply` に対応したファームウェア（[zmk-config-rokibo_rev2#45](https://github.com/ihiroky/zmk-config-rokibo_rev2/pull/45) 以降）が必要です。それより古いファームウェアでは、スクロールレイヤーの参照だけに対応します。

### 標準入力

```sh
rokibo get > trackball.txt
rokibo set - < trackball.txt
rokibo combo get 0 | rokibo combo add 1 - positions=2,3
rokibo behavior get tap-dance:0 | rokibo behavior add tap-dance:1 - name=写し
```

- `KEY=VALUE` の形で設定を受け取る `set` と `add` のすべてで使えます。マクロの手順とキーマップの割り当ても渡せます。
- 1行が引数1つです。空白を含んでいても引用符は要りません。空の行は無視します。
- 同じ設定が引数にもあれば、引数を使います。マクロの手順だけは、書いた順につなげます。
- 標準入力が空なら、何も変更せずに終わります。
- 1回のコマンドで変える範囲は、引数で指定するときと同じです。すべてのコンボやキー動作をまとめて変えるには、[`apply`](#ファイルでまとめて変更) を使います。

### センサー

```sh
rokibo sensor get
rokibo sensor set cpi=1200
rokibo sensor set rest1_sample_ms=50 rest1_downshift_ms=6000
```

- ドングルから変更するときは、右側の電源を入れておきます。
- 1回の `set` に書いた設定をまとめて保存します。1つでも失敗したら、どれも変更しません。
- REST2 と REST3 に移るまでの時間は、確認の間隔によって指定できる範囲が変わります。範囲外の組み合わせは保存しません。
- `--discard-unsaved` は、センサーの保存していない変更をすべて破棄します。

設定の一覧は `rokibo sensor set --help` にあります。ドングルと右側の両方に、[zmk-config-rokibo_rev2#48](https://github.com/ihiroky/zmk-config-rokibo_rev2/pull/48) 以降のファームウェアが必要です。

### ディスプレイとタッチパッド

```sh
rokibo display get
rokibo display set auto_off_seconds=30 battery_low=15
rokibo touchpad get scroll_scale_percent
rokibo touchpad set scroll_scale_percent=300 invert_y=false
```

- 1回の `set` に書いた設定をまとめて保存します。1つでも失敗したら、どれも変更しません。
- `display` は IPS 付きドングルの画面の設定です。`logo_ms` は次の起動から、ほかの設定はすぐに反映します。
- `touchpad` は、ボールで行うスクロール、ズーム、スワイプの設定です。次の操作から反映します。
- `--discard-unsaved` は、対象のディスプレイまたはタッチパッドの、保存していない変更をすべて破棄します。

設定の一覧は `rokibo display set --help` と `rokibo touchpad set --help` にあります。[zmk-config-rokibo_rev2#49](https://github.com/ihiroky/zmk-config-rokibo_rev2/pull/49) 以降のファームウェアが必要です。

### キーマップ

```sh
rokibo keymap list
rokibo keymap get 0
rokibo keymap get 0 30 33
rokibo keymap set 0 30=key:ESC 33="Layer-Tap:2:BSPC"
rokibo keymap get 0 > base.txt
rokibo keymap set 0 - < base.txt
rokibo keymap get 0 | rokibo keymap set 5 - 0=key:Q
rokibo keymap rename 5 マウス
```

- レイヤーの番号とキーの位置は0から始まります。キーの位置は Studio の表示より1小さい値で、配置図は `rokibo keymap set --help` にあります。
- 動作の書き方はキー動作やコンボと同じです。`"Runtime Macro:0"` のように、作ったマクロやキー動作も指定できます。
- 名前の付いた引数は、`"Mouse Key Press:MB1"` や `"Bluetooth:Select Profile:0"` のように名前で表示します。指定には番号も使えます。
- 1回の `set` で変えるのは1レイヤーです。書かなかったキーは変えません。
- キーは1つずつ保存されます。途中で失敗すると一部のキーだけが変わることがあり、その場合は変わったキーを表示して終了コード5で終わります。同じコマンドをもう一度実行すると、残りのキーを変更します。
- `set` を途中で止めると、保存していない変更が再起動まで残ることがあります。続けて変更するには `--discard-unsaved` を付けます。
- `--discard-unsaved` は、全レイヤーの割り当て、レイヤーの順序、物理配列の保存していない変更を破棄します。
- レイヤー名は19バイト以内です。ほかのアプリで変えて保存していないレイヤー名は検出できず、次の保存で一緒に保存されます。

ファームウェアの更新は要りません。

### キー動作

```sh
rokibo behavior list
rokibo behavior get tap-dance:0
rokibo behavior add tap-dance:0 name=Esc/Caps bindings=key:ESC,key:CAPS
rokibo behavior add mod-morph:0 normal=key:BSPC morph=key:DEL mods=LSHFT,RSHFT
rokibo behavior set "Mod-Tap" tapping_term_ms=180 flavor=balanced
rokibo behavior reset tap-dance:0
```

- Tap Dance と Mod-Morph は `tap-dance:0` のように番号で、Hold-Tap は名前で指定します。同じ名前が複数あるときは、表示される `#39` のような番号を使います。
- キーは `key:LSHFT+N2` のように [ZMK のキー名](https://zmk.dev/docs/keymaps/list-of-keycodes)で、ほかの動作は `"Momentary Layer:1"` のように名前と引数で指定します。
- `EXCL` などの記号名も使えます。入力される文字はパソコンの配列で変わるため、表示は `LSHFT+N1` の形です。
- 1回のコマンドで変えるのは1件です。書いた設定をまとめて保存し、書かなかった設定は変えません。
- `add` は空いている番号にだけ作成します。削除した番号がキーマップに残っていると、そのキーが新しい定義で動きます。
- `reset` は Tap Dance と Mod-Morph の定義を削除し、Hold-Tap を初期設定に戻します。
- ほかの Tap Dance や Mod-Morph に写すには、`get` の出力を `-` で渡します（[標準入力](#標準入力)）。
- Hold-Tap の判定の設定だけを別の Hold-Tap に写すには、名前と動作の行を除きます: `rokibo behavior get "Mod-Tap" | grep -vE '^(name|hold|tap)=' | rokibo behavior set "Layer-Tap" -`。動作を変えられない Hold-Tap に違う動作を渡すと、何も変更せずに失敗します。
- 作った定義をキーに割り当てるには [`keymap set`](#キーマップ) を使います。
- `--discard-unsaved` は、すべてのキー動作の保存していない変更を破棄します。

設定の一覧は `rokibo behavior set --help` にあります。キー動作の変更には、[zmk-config-rokibo_rev2#47](https://github.com/ihiroky/zmk-config-rokibo_rev2/pull/47) 以降のファームウェアが必要です。

### コンボ

```sh
rokibo combo list
rokibo combo add 0 name=Esc positions=0,1 binding=key:ESC
rokibo combo set 0 layers=1,2 timeout_ms=40
rokibo combo set 0 enabled=false
rokibo combo delete 0
rokibo combo defaults get
rokibo combo defaults set timeout_ms=60
```

- コンボは番号で指定します。番号とキーの位置は0から始まります。キーの位置は Studio の表示より1小さい値です。
- `binding` の書き方はキー動作と同じです。`"Runtime Tap Dance:0"` のように、作ったキー動作も指定できます。
- 1回のコマンドで変えるのは1件です。書いた設定をまとめて保存し、書かなかった設定は変えません。
- `add` は空いている番号にだけ作成します。
- `timeout_ms`、`require_prior_idle_ms` が0、`slow_release` が `default` のコンボは、`combo defaults` の共通設定に従います。
- `--discard-unsaved` は、すべてのコンボと共通設定の保存していない変更を破棄します。

設定の一覧は `rokibo combo set --help` と `rokibo combo defaults set --help` にあります。[zmk-config-rokibo_rev2#50](https://github.com/ihiroky/zmk-config-rokibo_rev2/pull/50) 以降のファームウェアが必要です。

### マクロ

```sh
rokibo macro list
rokibo macro add 0 name=挨拶 "text:Hello, world" delay:100 tap:key:ENTER
rokibo macro set 0 name=署名
rokibo macro get 0 > macro.txt
rokibo macro set 0 - < macro.txt
rokibo macro get 0 | rokibo macro add 1 name=写し -
rokibo macro get 0 | rokibo macro set 0 - tap:key:ENTER
rokibo macro delete 0
rokibo macro defaults set tap_ms=40
```

- マクロは番号で指定します。キーマップとコンボの「Runtime Macro」は、この番号でマクロを選びます。名前を変えても番号は変わりません。
- 手順は `step=<手順>` と書き、`step=` は省略できます。書いた順に実行します。`set` で手順を1つでも書くと、手順全体を置き換えます。
- `tap:`、`press:`、`release:` に続く動作の書き方は、コンボの `binding` と同じです。
- `text:` が送るのは US 配列のキーです。パソコンが JIS 配列だと、入力される記号が変わります。
- `-` で[標準入力](#標準入力)から読んだ手順は、コマンドの履歴に残りません。パスワードなどを登録するときにも使えます。
- 名前はほかのマクロと重複できません。
- 1回のコマンドで変えるのは1件です。失敗したら、何も変更しません。
- `--discard-unsaved` は、すべてのマクロと共通設定の保存していない変更を破棄します。

手順の一覧は `rokibo macro set --help` にあります。一覧の参照以外には、[zmk-config-rokibo_rev2#51](https://github.com/ihiroky/zmk-config-rokibo_rev2/pull/51) 以降のファームウェアが必要です。

### Bluetooth

```sh
rokibo bluetooth list
rokibo bluetooth select 1
rokibo bluetooth rename 1 仕事用PC
rokibo bluetooth unpair 1 --yes
rokibo bluetooth output
rokibo bluetooth output ble
```

- プロファイルの番号は0から始まります。キーマップの `BT_SEL` や Studio の表示と同じ番号です。
- `list` の `*` は選択中のプロファイルです。
- `rename` はペアリング済みのプロファイルに使えます。`""` を指定すると名前を消します。
- `unpair` は `--yes` を付けたときだけ実行します。付けなければ、相手を表示して終わります。
- `output` は、USB と Bluetooth の両方につながっているときの入力先です。`ble` に変えると、USB では通信できなくなることがあります。ドングルは、USB を挿し直すと `usb` に戻ります。
- 機器が接続されていないプロファイルに切り替えると、キーボードが自動でロックします。

参照はこれより前のファームウェアでも使えます。変更には、[zmk-config-rokibo_rev2#52](https://github.com/ihiroky/zmk-config-rokibo_rev2/pull/52) 以降のファームウェアが必要です。それより前では、切り替えの応答が届かないことがあります。

### ファイルでまとめて変更

```sh
rokibo export > rokibo.txt
rokibo export combo macro > part.txt
rokibo apply --dry-run rokibo.txt
rokibo apply rokibo.txt
```

`export` は、Bluetooth 以外の設定を1つのファイルに書き出します。編集して `apply` に渡すと、現在の値と違う設定だけを保存します。控えを取り、後で戻すときにも使えます。

```text
# 行頭が # の行はコメント
[combo 0]
name=Esc
positions=0,1
binding=key:ESC

[keymap 0]
name=Base
30=key:ESC

[unused]
combo=1,2,3,4,5,6,7
```

- 見出しの下には、`get` の出力と同じ行を書きます。見出しの一覧は `rokibo apply --help` にあります。
- 書かなかった見出しと設定は変更しません。一部だけを書いたファイルも使えます。
- 空いている番号の見出しを書くと作成します。`[unused]` に書いた番号は削除します。両方に書いた番号は、見出しを優先します。
- `export` は空き番号を `[unused]` に書き出します。そのファイルを `apply` すると、書き出した後に追加したマクロ、コンボ、Tap Dance、Mod-Morph は削除されます。
- `--dry-run` は、検証と差分の表示だけを行います。`apply` は確認を求めずに保存するので、先に使ってください。
- 誤りがあれば、行番号を付けてすべて表示し、何も変更しません。ただし、センサー、ディスプレイ、タッチパッドの値の範囲は、保存するときにキーボードが確かめます。`--dry-run` では見つかりません。
- 保存は1件ずつ行います。途中で失敗するとそこで止まり、保存済みの設定は元に戻しません。もう一度実行すると、残りを変更します。1件以上を保存した後の失敗は、終了コード5で終わります。
- ファイルに書いた対象に保存していない変更が残っていると、何も変更せずに終わります。`--discard-unsaved` を付けると、同じ種類の保存していない変更をすべて破棄してから保存します。
- ほかのアプリで変えて保存していないレイヤー名は検出できません。ファイルの名前と同じだと書き込まないので、再起動で消えます。
- センサーの設定も書き出すので、右側の電源を入れておきます。右側なしで書き出すには、ほかの種類を指定します。
- 一度変えたキーは、元の割り当てに戻しても保存されたまま残ります。その後にファームウェア側のキーマップを変えても、そのキーには反映されません。反映するには `rokibo reset` で初期化します。
- マクロの内容は平文で書き出します。パスワードなどを登録しているときは、ファイルの扱いに注意してください。

### 設定の初期化

```sh
rokibo reset --yes
rokibo reset --yes --wait-unlock
```

- キーマップ、キー動作、コンボ、マクロ、トラックボール、センサー、ディスプレイ、タッチパッドの設定を、すべて初期値に戻します。元に戻せません。一部だけの初期化はできません。
- ほかのアプリの保存していない変更も消えます。Bluetooth のペアリングとプロファイル名は残ります。
- `--yes` を付けたときだけ実行します。付けなければ、何も変更せずに終わります。
- ドングルから実行するときは、右側の電源を入れておきます。右側が未接続なら、何も変更せずに終わります。初期化するのは、ドングルの設定と右側のセンサーの設定です。
- 最後に、センサーの設定が初期値に戻ったことを確かめます。途中で失敗した場合や確認できない場合は、終了コード5で終わります。

接続先と右側の両方に、[zmk-config-rokibo_rev2#48](https://github.com/ihiroky/zmk-config-rokibo_rev2/pull/48) 以降のファームウェアが必要です。

### 終了コード

終了コードは `rokibo --help` を参照してください。

## コーディングエージェントから使う

[skills/rokibo/SKILL.md](skills/rokibo/SKILL.md) に、エージェント向けの手順と注意をまとめています。
置き場所はエージェントによって違うので、使っているエージェントに次のように頼んでください。

```text
https://github.com/ihiroky/rokibo-cli の skills/rokibo を、あなたが使えるスキルとしてインストールして
```

戻しにくい操作の前に確認を取ることや、マクロの内容を読まないことは、スキルによる指示です。強制はできないので、確実に止めるにはエージェントの権限設定を使ってください。

## 開発

`proto/` は各モジュールからの写しです。`zmk-config-rokibo_rev2` の west ワークスペースを更新したあと、次のコマンドで取り込みます。C コンパイラが必要です。

```sh
scripts/sync-proto.sh ../zmk-config-rokibo_rev2
```

設計は [docs/rpc-design.md](docs/rpc-design.md) にあります。

## ライセンス

[MIT](LICENSE) です。`proto/` の各ファイルには、同じディレクトリの `LICENSE` を適用します。
