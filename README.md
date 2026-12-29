# Switchbot Exporter

SwitchBot API のステータスを Prometheus に公開する Rust 製 exporter です。
`GET /metrics` で battery、humidity、temperature、CO2、voltage、weight、electric current を取得できます。

## ドキュメント

- [バイナリの導入・設定・停止](docs/native-distribution.md)
- [Exporter 仕様](docs/exporter.md)
- [開発・検査・配布](docs/development.md)
- [MIT License](LICENSE)

## 利用方法

Docker image は `linux/amd64` と `linux/arm64` に対応します。GitHub Release では Linux x64・Windows x64/ARM64・macOS ARM64 の実行バイナリを配布します。各 OS の導入手順は「バイナリの導入・設定・停止」を参照してください。

### 1. Docker 用の設定を用意する

作業ディレクトリを作り、GitHub の [env.example](env.example) をダウンロードして、同じディレクトリに `.env` を作ります。

```sh
mkdir -p switchbot-exporter
cd switchbot-exporter
curl --fail --location --output env.example \
  https://raw.githubusercontent.com/mizucopo/switchbot-exporter/main/env.example
cp -i env.example .env
```

[SwitchBot 公式の手順](https://github.com/OpenWonderLabs/SwitchBotAPI#getting-started)に沿ってアプリで API トークンとシークレットを取得します。`.env` を編集し、必須項目の `SWITCHBOT_API_TOKEN` と `SWITCHBOT_API_SECRET` の値を置き換えて保存してください。認証情報を含む `.env` はコミットしたり公開したりしないでください。

### 2. Docker イメージを取得して起動する

`.env` を保存した作業ディレクトリで、次のコマンドを実行します。`--env-file .env` はホスト側のこのディレクトリにある `.env` を読み込みます。

```sh
docker pull mizucopo/switchbot-exporter:latest
docker run --rm -d \
  -p 9171:9171 \
  --env-file .env \
  mizucopo/switchbot-exporter:latest
```

`.env` で `SERVER_PORT` を変更した場合は、`-p 9171:9171` の右側を同じポート番号に変更してください。

### 3. メトリクスを確認する

```sh
curl -i http://localhost:9171/metrics
```

- HTTP 200 で `switchbot_device_battery{...} 95` のように `switchbot_device_` から始まるサンプル行があれば、メトリクスを取得できています。
- 一部の端末が欠測しても HTTP 200 です。PromQL の `switchbot_scrape_devices_failed > 0` で部分欠測を検出できます。
- 取得対象の端末がない場合は HTTP 200 で対象数・成功数・失敗数がすべて 0 になります。対象外の機種は集計に含めません。
- 設定不備や API 認証エラーなどで取得全体に失敗すると HTTP 500 が返ります。原因の切り分けは「Exporter 仕様」の失敗時の応答と cache の扱いを参照してください。

たとえば、対象の 3 台のうち 1 台が欠測すると、正常端末の測定値に加えて次の 3 行が返ります。

```text
switchbot_scrape_devices_target 3
switchbot_scrape_devices_successful 2
switchbot_scrape_devices_failed 1
```

### 設定項目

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

旧版から更新する場合は「Exporter 仕様」の旧キャッシュ設定からの移行を参照してください。

## CLI のローカル実行

ソースから実行する場合は Rust 1.94 以上を利用します。標準 toolchain は `rust-toolchain.toml` に記載しています。

```sh
cargo build --release --locked
./target/release/switchbot-exporter exporter
./target/release/switchbot-exporter devices
./target/release/switchbot-exporter device-status DEVICE_ID
./target/release/switchbot-exporter metrics
```

`devices` と `device-status` は JSON、`metrics` は Prometheus text を標準出力へ返します。`metrics` も端末別の失敗を隔離し、部分成功は終了コード0、全体失敗は非0になります。
停止方法は「バイナリの導入・設定・停止」を参照してください。
