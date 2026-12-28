# Exporter 仕様

## 実行構成

単一の Rust binary・単一プロセスで動作する。HTTP と非同期処理に axum / tokio、API GET に reqwest / rustls、JSON に serde、署名に hmac / sha2 / base64 を使用する。

HTTP application state は一つの SwitchBot client を遅延生成し、mutex で同時 scrape の取得を直列化する。URL ごとの cache をプロセス内で共有し、TTL は単調時計で判断する。ディスクへの書き込みは行わず、再起動時には cache が空になる。

## API と取得対象

SwitchBot API v1.1 の GET endpoint を使う。認証には HMAC-SHA256 / Base64 署名、millisecond timestamp、空 nonce を使用する。

`devices` はすべての physical `deviceList` を JSON で返す。メトリクス取得時は `Bot`、`Ceiling Light`、`Color Bulb`、`Contact Sensor`、`Curtain`、`Hub Mini`、`Indoor Cam`、`Meter`、`MeterPro(CO2)`、`Motion Sensor`、`Plug Mini (JP)`、`Remote` を対象にする。infrared remote list は対象外とする。`deviceType` の欠落は `-` として一覧に残し、メトリクス取得対象から除く。

## API の取得間隔と利用制限

URL ごとの有効な cache を最初に確認する。hit した場合は利用制限中でも通信せず即座に返す。実際に GET を送るときだけ、前回の完了から `DELAY_SECOND` に満たない分を待つ。成功、通信失敗、timeout、HTTP・JSON・API エラーに共通で、最後の取得後に追加の待機はない。各 request の timeout と端末の取得順序は維持する。

次の応答を受けると、一覧・端末 status に共通の利用制限を設定する。

- [HTTP 429](https://github.com/OpenWonderLabs/SwitchBotAPI#standard-http-error-codes) または `Retry-After` 付きの HTTP 503。
- JSON の `statusCode` が 429、または `message` が `Too Many Requests`、`Requests reached the daily limit`、`Rate limit exceeded` のいずれか（前後の空白と英字の大小は無視）。[利用制限の報告例](https://github.com/OpenWonderLabs/SwitchBotAPI/issues/395)にある 190 は通常の端末エラーにも使われるため、190 だけでは判定しない。

`Retry-After` は正の整数秒または未来の HTTP 日付を受け付ける。日付は受信時のシステム時刻との差に変換し、以後は単調時計で経過時間を測る。ヘッダーなし・不正値・0・過去の日付は 60 秒とする。いずれも `RATE_LIMIT_MAX_SECOND`（既定 3600 秒）を上限とし、整数の範囲を超える桁数の秒数も上限に切り詰める。

制限は cache の有効・無効にかかわらず同じ client の scrape 間で共有し、プロセス終了時に破棄する。制限中は解除を待たず、cache のない対象端末を欠測とする。一覧の cache がなければ全体失敗となる。自動再試行は行わず、解除後は通常の取得間隔を満たしてから新規取得を再開する。

## HTTP とメトリクス

`/metrics` は `text/plain; charset=utf-8` を返し、GET / HEAD / OPTIONS に対応する。未知の path は 404、未対応 method は 405 とする。

数値の単位・scale は API の値をそのまま使い、欠落 metric は省略する。端末 sample がなくても全 family の HELP / TYPE を出力する。端末別の label は `device_id` / `device_name`、すべて gauge とする。

| API field | Prometheus metric | HELP |
| --- | --- | --- |
| `battery` | `switchbot_device_battery` | SwitchBot Battery level |
| `humidity` | `switchbot_device_humidity` | SwitchBot Humidity |
| `temperature` | `switchbot_device_temperature` | SwitchBot Temperature |
| `CO2` | `switchbot_device_co2` | SwitchBot CO2 |
| `voltage` | `switchbot_device_voltage` | SwitchBot Voltage |
| `weight` | `switchbot_device_weight` | SwitchBot Weight |
| `electricCurrent` | `switchbot_device_electric_current` | SwitchBot ElectricCurrent |

family は表の順序、sample はデバイス一覧の順序で出力する。重複 ID は最初の出現順序を保ち、値と名前は最後の定義を使う。label 内の引用符・バックスラッシュ・改行は Prometheus escape に変換する。HTTP 本文に末尾改行を付けず、`metrics` CLI には改行を付ける。浮動小数点数は Rust JSON serializer の文字列表記を使用する。

### scrape ごとの端末数

HTTP 200 と `metrics` CLI の正常終了時は、端末別の出力に続けてラベルなしの gauge を 3 種類出力する。毎回の対象一覧を基に集計し、前回までの結果は加算しない。

| Prometheus metric | 意味 |
| --- | --- |
| `switchbot_scrape_devices_target` | 対象機種の一覧項目数。成功数と失敗数の合計。対象外機種・赤外線は除く |
| `switchbot_scrape_devices_successful` | 有効な status が得られた件数。cache hit と、対象の測定項目がない正常な status も含む |
| `switchbot_scrape_devices_failed` | 取得・変換に失敗した件数。利用制限で取得を見送った対象も含む |

PromQL の `switchbot_scrape_devices_failed > 0` で部分欠測を、`switchbot_scrape_devices_target == 0` で対象ゼロを確認できる。HTTP 500 では集計値も返らないため、scrape 全体の失敗は Prometheus の `up` で確認する。

## 失敗時の応答

端末の status 取得または変換の失敗は、その端末全体の欠測として扱い、残りの対象端末を取得する。HTTP エラー（401/403を除く）、API の `statusCode` が存在して100以外、不正 JSON、`body` の欠落・null・object 以外、対象 metric の不正値が該当する。端末の全 metric を検証してから追加するため、一つでも不正値があれば、その端末の途中までの値や名前も反映しない。

| 状況 | HTTP | 公開内容 |
| --- | --- | --- |
| 一部端末だけ失敗 | 200 | 正常端末の sample と端末数の集計 |
| 全対象端末が失敗 | 500 | 固定本文 `Internal Server Error` |
| 一覧の取得・形式検証に失敗 | 500 | 同じ固定本文。status 取得は行わない |
| 設定・client 初期化異常、いずれかの API の HTTP 401/403 | 500 | 同じ固定本文。部分結果も公開しない |
| 対象端末ゼロ（空一覧・対象外機種だけ） | 200 | 対象数・成功数・失敗数がすべて 0。端末別の sample はなし |

正常な status object に対象 metric がない場合も正常取得として扱い、その端末の sample を省略する。`metrics` CLI も同じ取得方針を使い、部分成功・対象端末ゼロは終了コード0、全体失敗は非0とする。

失敗端末は0や期限切れの過去値で補完しない。TTL 内の正常 cache は引き続き利用する。HTTP・API・JSON エラーは保存せず、メトリクス取得で発見した status の形式・値の異常と一覧の形式異常も cache から除外し、利用制限がなければ次の scrape で再取得する。正常端末の cache は保持する。

欠測が生じた scrape は標準エラーへ欠測端末数だけを記録する。token・secret・upstream の生本文はこの通知や HTTP 応答へ含めない。端末名は欠測通知や HTTP 500 のエラー応答へ含めない。HTTP 200 では正常端末の `device_name` ラベルを公開する。

API の失敗診断は CLI・HTTP server ともに、失敗の種類や HTTP status code など入力値を含まない情報に限定する。不正な一覧の値、要求 URL の端末 ID、HTTP の理由句は記録しない。成功時の `devices` / `device-status` の JSON 標準出力と、正常端末のメトリクス label は引き続き端末情報を含む。

## 設定

設定一覧と既定値は [README](../README.md#利用方法) を参照する。環境変数が `.env` より優先される。`.env` は作業 directory から親へ探索し、最初に見つかった一つだけを読み込む。引用符の除去と値の前後の空白除去を行い、重複キーは最後の定義を採用する。`export` prefix、inline comment、変数・escape 展開は行わない。

proxy はプロセス環境の `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY`（小文字表記も可）を使う。独自 CA は `REQUESTS_CA_BUNDLE`、未設定または空なら `CURL_CA_BUNDLE` の PEM bundle ファイルを使用し、証明書・hostname を検証する。不正・空・読込不能な bundle は取得失敗とする。

### 旧キャッシュ設定からの移行

廃止された `CACHE_DIR` は値にかかわらず無視される。

- `CACHE_DIR=` でキャッシュを無効にしていた場合は、更新前にその行を削除し、`CACHE_EXPIRE_SECOND=0` に設定する。有効期間を指定しないまま更新すると、既定の 600 秒でキャッシュが有効になる。
- `CACHE_DIR` にパスを指定していた場合は、その設定を削除できる。現在はメモリだけに保存するため、ディスク上のキャッシュやパスの移行は不要。
