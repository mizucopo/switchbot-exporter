# 設定

環境変数が `.env` の値より優先されます。
実行時の working directory から親へ探索し、最初に見つかった `.env` を読み込みます。
Docker では `--env-file` を使うか、`/app/.env` にファイルを mount します。

| 環境変数 | 必須 | 既定値 | 役割 |
| --- | --- | --- | --- |
| `SWITCHBOT_API_TOKEN` | ◯ | — | SwitchBot API token |
| `SWITCHBOT_API_SECRET` | ◯ | — | SwitchBot API secret |
| `SERVER_PORT` | | `9171` | `0.0.0.0` で listen する port。Docker でも適用 |
| `CACHE_EXPIRE_SECOND` | | `600` | URL ごとのメモリキャッシュの有効期間（秒）。正の整数で有効、0 以下で無効 |
| `DELAY_SECOND` | | `1` | API GET の成功・失敗から次の送信までの最小間隔（秒）。小数・0 を指定可能 |
| `RATE_LIMIT_MAX_SECOND` | | `3600` | API 利用制限時に新規取得を止める秒数の上限。1〜4294967295 の整数 |
| `API_TIMEOUT_SECOND` | | `30` | API GET の送信から本文受信までの timeout 秒数。正の有限値 |
| `REQUESTS_CA_BUNDLE` | | 未設定 | HTTPS 検証に使う PEM CA bundle ファイル。指定時はこの bundle のみを信頼 |
| `CURL_CA_BUNDLE` | | 未設定 | `REQUESTS_CA_BUNDLE` が未設定または空のときの CA bundle |

proxy は `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY`（小文字表記も可）をプロセス環境から読み込みます。Docker の `--env-file` や shell の `export` で渡してください。独自 CA を使う場合は PEM bundle ファイルを container 内へ mount し、そのパスを指定します。CA directory は指定できません。

認証情報は最初の取得時に読み込みます。認証なしでも exporter の起動・help・version 確認はできます。取得失敗は欠測として扱い、0 や期限切れの値で補完しません。
キャッシュはプロセス内のメモリで共有され、再起動すると空になります。同時に複数の scrape があった場合、API へのアクセスは直列化されます。キャッシュの有効期間内は待機も API 呼び出しも行いません。

HTTP 429 などの利用制限を受けると、`Retry-After` の指定時間（未指定・不正値などは 60 秒）を上限の範囲で適用します。その間は新規取得を止め、取得済みの正常値と有効なキャッシュで応答します。制限が解けると次の scrape で取得を再開します。
