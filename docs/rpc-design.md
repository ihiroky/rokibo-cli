# 設定更新RPCの共通ルールと `rokibo__trackball` の設計

状態: 共通ルールは草案。`rokibo__trackball` は実装済み（2027-01-01）。

## 目的

設定を保存する手順をクライアントからファームウェアへ移し、どの言語のクライアントでも1回の要求で安全に保存できるようにする。
最初の対象は `rokibo__trackball` とし、ここで決めたルールをほかの設定に広げる。

現状、カーソル感度の保存では、クライアントが分母の書き込み、分子の書き込み、保存を別々に要求し、失敗時は元の値を書き戻している。
この手順は rokibo-studio の `src/device.js` にだけあり、クライアントを増やすたびに移植が必要になる。

## 前提となる制約

`zmk-config-rokibo_rev2` の `config/west.yml` が固定する版で確認した。

| 制約 | 内容 | 設計への影響 |
| --- | --- | --- |
| 要求の大きさ | 1要求のペイロードは192バイトが上限（`CONFIG_ZMK_STUDIO_RPC_RX_BUF_SIZE` に連動する既定値。実機では未測定） | トラックボールは最大32バイトで収まる。マクロは1件が最大256バイトなので分割が必要 |
| 保存失敗時の値 | Custom Settings の PERSIST は、RAM を更新してからフラッシュに書く。失敗しても RAM は新しい値のまま | 既存の破棄処理は RAM から読むため、元に戻せない。一括保存では旧値を控えて書き戻す |
| 保存先 | 感度は `cormoran_rip/mouse`、スクロールの倍率と対象レイヤーは `cormoran_rip/scroll` の2レコード | 両方を変えるとフラッシュへの書き込みが2回になる |
| ロック | `rokibo__trackball` の書き込みは解除が必要。`cormoran_rip` のハンドラーにはロック確認がない | 新しい更新要求は常に解除を必須にする |
| 倍率の計算 | `scale_val()` は倍率と積を `int16_t` で計算する | 大きな倍率や速い動きで桁あふれし得る。先に修正する |

## 共通ルール

### 読み取り

1. 状態の取得は1要求とし、現在値、既定値、`unsaved`、`api_version`、`revision` を返す。
2. ロック中も読める。入力内容が分かるマクロの中身などは例外とする。
3. `revision` は設定値から計算した値（CRC32）とする。クライアントは中身を解釈せず、一致だけを見る。回数のカウンターにすると、再起動で戻って別の状態と一致し得る。

### 更新

更新要求の名前は `Apply` とし、指定した項目だけを変える。ファームウェアは次の順に処理する。

1. ロックを確認する。
2. 全項目を検証する。
3. 遅延保存の待ちがあれば先に書き終える。その後も未保存の変更が残っていれば `UNSAVED_CHANGES` を返す。他のクライアントの編集を巻き込んで保存しないためである。
4. `expected_revision` が現在値と違えば `CONFLICT` を返す。
5. 値が変わらなければ、フラッシュに書かずに成功を返す。
6. 保存する。失敗したら旧値に戻し、`STORAGE_FAILED` を返す。戻せなければ `STATE_UNKNOWN` を返す。
7. 保存後の状態を返す。クライアントによる読み戻しは不要とする。

**保証の範囲**: エラー応答に対しては「全部変わるか、何も変わらないか」を保証する。ただし `STATE_UNKNOWN` は除く。
2レコードを書く途中で電源が切れた場合は、片方だけが変わり得る。各レコードは単独でも有効な設定なので、この場合は許容する。

### エラー

`ErrorResponse` に `code` を加える。番号は全サブシステムで共通とし、`message` はログ用とする。

| 番号 | コード | 機器の状態 | クライアントの対応 |
| --- | --- | --- | --- |
| 0 | `UNSPECIFIED` | 不明 | 旧ファームウェア。`message` を表示する |
| 1 | `LOCKED` | 変更なし | 解除キーを案内する |
| 2 | `INVALID_ARGUMENT` | 変更なし | 入力を直す |
| 3 | `CONFLICT` | 変更なし | 読み直して確認する |
| 4 | `UNSAVED_CHANGES` | 変更なし | 保存か破棄を利用者に選ばせる |
| 5 | `UNSUPPORTED` | 変更なし | 対応していないことを示す |
| 6 | `STORAGE_FAILED` | 旧値 | 失敗を示す |
| 7 | `STATE_UNKNOWN` | 不明 | 読み直し、再起動を案内する |
| 8 | `PERIPHERAL_UNAVAILABLE` | 変更なし | 右手側の接続を確認する |

ZMK 共通部が返す `meta.simple_error` の `UNLOCK_REQUIRED` は、`LOCKED` と同じに扱う。
nanopb の生成コードが衝突しないよう、各 `.proto` に同じ番号の enum を置き、番号の一致を CI で検査する。

### 応答が届かなかったとき

保存後に応答だけが失われることがある。クライアントは `Apply` をそのまま再送せず、状態を取得する。

- 目的の値になっていれば成功とする。
- `revision` が送信前と同じなら再送してよい。
- どちらでもなければ競合として扱う。

### 互換性

1. 既存のタグと意味は変えない。削除したタグは `reserved` にする。
2. 新機能の有無は `api_version` で判定する。`0` または欠落は旧ファームウェアを表す。未知の要求を送って判定しない。旧ファームウェアはロック中の未知の要求に「解除が必要」と返すため、区別できない。
3. 後方互換の追加で `api_version` を1増やす。互換を保てない変更は、新しいサブシステム名にする。
4. サブシステム番号は接続のたびに名前から引く。

### 192バイトに収まらない更新

`Begin`（`expected_revision` を渡す）、`Append`、`Commit` に分け、`Commit` までは有効な設定に触れない。詳細はマクロの設計時に決める。

## `rokibo__trackball`

定義の全文: [trackball.proto](https://github.com/ihiroky/zmk-module-runtime-input-processor/blob/main/proto/rokibo/trackball/trackball.proto)

### 追加するもの

| 追加 | 内容 |
| --- | --- |
| `Config.pointer_scale`、`scroll_scale` | カーソル感度とスクロール倍率。`defaults` にも入る |
| `Info.api_version`、`revision` | 機能の判定と競合の検出 |
| `ApplyRequest` | 対象レイヤー、感度、スクロール倍率の一括保存 |
| `ErrorResponse.code` | 共通のエラーコード |

倍率は小数ではなく分数で渡す。1/3 のような既存の値も正確に表せ、クライアントは 1.5 を `150/100` として送れる。約分は機器が行う。
CPI は右手側に保存され、別の経路を通るため含めない。

### 例: 感度を1.5倍にする

```
→ get_info {}
← info { config { scroll_layers: 64 pointer_scale { 1/1 } scroll_scale { 1/1 } ... }
         api_version: 1  revision: 0x5A17C3E0 }
→ apply { expected_revision: 0x5A17C3E0  pointer_scale { 150/100 } }
← info { config { pointer_scale { 3/2 } ... }  revision: 0x91B204D7 }
```

`revision` の値は例である。

### ファームウェアの変更

対象は `ihiroky/zmk-module-runtime-input-processor`。

1. **倍率計算の修正**: `scale_val()` の途中計算を `int64_t` にし、結果を `int16_t` の範囲に収める。余りは `int16_t` で保持されるので、分母の上限を10000とする。分子の上限65535は、Studio の現在の上限655.35倍に合わせた。
2. **カーソル側との関連付け**: 現在の `settings-processor` はスクロール側だけを指す。省略可能な `pointer-processor` を Devicetree に追加し、`zmk-config-rokibo_rev2` のキーマップで `&mouse_runtime_input_processor` を指定する。指定がなければ `pointer_scale` を返さず、更新には `UNSUPPORTED` を返す。
3. **未保存の管理**: プロセッサーごとに未保存フラグを持つ。`cormoran_rip` の MEMORY の書き込みと `SetConfig` で立て、保存と破棄で下ろす。PERSIST は保存が予約済みなので未保存に数えない。PERSIST の保存はレコード全体を書くため、完了時には MEMORY の変更も保存されフラグが下りる。
4. **`Save` と `Discard` の対象拡大**: `unsaved` が両プロセッサーを表すようになるため、どちらも両方を対象にする。
5. **`Apply` の実装**: 予約済みの遅延保存（既定で60秒待つ）を最初に実行し、その後、変更のあるレコードだけを書く。予約を取り消すだけにすると、ほかのクライアントの変更がフラッシュに残らない。遅延保存に失敗したら `STORAGE_FAILED` を返し、`Apply` の変更は行わない。失敗時は旧レコードを Custom Settings に書き戻し、動作中の値も戻す。
6. **`revision` の計算**: 対象レイヤーと2つの倍率だけを、決まった順序で CRC32 にかける。保存レコードの構造体には詰め物のバイトが含まれるので、そのままでは使わない。

### 3種類の値の扱い

`cormoran_rip` の倍率には、動作中の値、保存の対象になる RAM 上の値（基準値）、フラッシュの値がある。
TEMPORARY の書き込みは動作中の値だけを変える。

- `Config` と `revision` は基準値から作る。動作中の値を返すと、一時的な倍率を `get` や `export` で読み、`apply` で保存してしまうためである。既存の `zmk_input_processor_runtime_get_config()` が基準値を返すので、これを使う。
- `unsaved` は、MEMORY の書き込みで基準値が変わり、まだ保存していないことを表す。TEMPORARY は含めない。
- `Apply` で倍率を指定すると、基準値と動作中の値の両方を置き換え、一時的な倍率は終わる。指定しなかった倍率の一時的な値は残す。

### テスト

既存の `src/test/trackball_scroll_test.c` に加える。

- 3項目の一括保存と、再読み込み後の保持
- 1項目でも不正なら、ほかの項目も変わらない
- 2レコード目の保存失敗で、両方が旧値に戻る
- 競合、未保存の変更あり、ロック中の各エラー
- 対象レイヤー `0` と、項目の省略を区別する
- 値が同じなら書き込みが起きない
- `cormoran_rip` の PERSIST 直後の `Apply` が成功し、両方の変更が残る
- TEMPORARY の倍率が `Config`、`revision`、保存値に混ざらない
- 旧クライアントの `SetConfig` → `Save` が従来どおり動く
- 大きな倍率と移動量で符号が反転しない

実機では、右手側 central とドングルの両方で保存と再起動後の保持を確認する。

### クライアント

- **Studio**: `api_version` が1以上なら `Apply` を使い、`0` なら現在の手順を使う。
- **CLI**: Rust で `.proto` からコードを生成する。`api_version` が `0` の機器では読み取りだけに対応し、更新時はファームウェアの更新を案内する。旧手順は移植しない。

## 実装の順序

1. 倍率計算の修正（2027-01-01 完了）
2. `rokibo__trackball` の拡張とテスト（2027-01-01 完了。ihiroky/zmk-module-runtime-input-processor#5）
3. `zmk-config-rokibo_rev2` の更新と実機確認（ihiroky/zmk-config-rokibo_rev2#45。IPS 付きドングルは確認済み、右手側 central の実機は未確認）
4. Studio の対応（rokibo-studio の `feat/trackball-apply`。実機で確認済み）
5. CLI の `info`、`get`、`set`（2027-01-01 完了。IPS 付きドングルで確認済み）

`UNSAVED_CHANGES` の対応は、現時点ではメッセージの案内だけとする。保存か破棄を CLI と Studio から選ぶ機能は、共通ルールの見直しで検討する。

最初の機能をここまで通してから共通ルールを見直し、残りの機能を1つずつ進める。

cormoran の各モジュールの変更は、`ihiroky` のフォーク上に実装して実機で確認する。上流への提案は、確認が済んでから検討する（2027-01-01 決定）。

## 未決事項

| 項目 | 推奨 |
| --- | --- |
| `cormoran_rip` の書き込みにロック解除を必須とするか | 必須にする。DYA Studio でも事前の解除が必要になる。汎用の Custom Settings RPC でも `mouse` と `scroll` は解除なしで書けるので、ハンドラーの確認と、設定定義の書き込み権限（SECURE）の両方を変える |
| `.proto` の置き場所 | 各モジュールを正とし、CLI は `west.yml` の固定版から取り込む |
| 旧手順を Studio から外す時期 | `Apply` 対応版の公開後に決める |
