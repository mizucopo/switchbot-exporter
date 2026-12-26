# Switchbot Exporter

SwitchBot API のステータスを Prometheus に公開する Rust 製 exporter です。
`GET /metrics` で battery、humidity、temperature、CO2、voltage、weight、electric current を取得できます。

## 利用方法

Docker image に加え、GitHub Release で Linux x64・Windows x64/ARM64・macOS ARM64 の実行バイナリを配布します。[バイナリの導入・設定・停止](docs/native-distribution.md)と[対応機種・メトリクス・HTTP 仕様](docs/exporter.md)を参照してください。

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
- 設定不備や API 認証エラーなどで取得全体に失敗すると HTTP 500 が返ります。原因の切り分けは [失敗時の応答と cache の扱い](docs/exporter.md#失敗時の応答)を参照してください。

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

認証情報は最初の取得時に読み込みます。端末ごとの取得・変換に一部失敗しても、正常端末のメトリクスを HTTP 200 で返します。失敗端末の値は欠測となり、0 や期限切れの過去値では補完しません。欠測端末数は標準エラーへ記録します。
認証なしでも exporter の起動・help・version 確認はできます。
キャッシュはプロセス内のメモリで共有され、再起動すると空になります。同時に複数の scrape があった場合、API へのアクセスは直列化されます。キャッシュの有効期間内は待機も API 呼び出しも行いません。

HTTP 429 などの[利用制限](docs/exporter.md#api-の取得間隔と利用制限)を受けると、`Retry-After` の指定時間（未指定・不正値などは 60 秒）を上限の範囲で適用します。その間は新規取得を止め、取得済みの正常値と有効なキャッシュで応答します。制限が解けると次の scrape で取得を再開します。

### 旧キャッシュ設定からの移行

`CACHE_DIR` は廃止され、値にかかわらず無視されます。

- `CACHE_DIR=` でキャッシュを無効にしていた場合は、更新前にその行を削除し、`CACHE_EXPIRE_SECOND=0` に設定してください。秒数を指定しないまま更新すると、既定の 600 秒でキャッシュが有効になります。
- `CACHE_DIR` に値がある場合は、その設定を削除できます。ディスクには保存しないため、パスの移行は不要です。

## ローカル実行

Rust 1.94 以上を利用します。標準 toolchain は `rust-toolchain.toml` に記載しています。

```sh
cargo build --release --locked
./target/release/switchbot-exporter exporter
./target/release/switchbot-exporter devices
./target/release/switchbot-exporter device-status DEVICE_ID
./target/release/switchbot-exporter metrics
```

`devices` と `device-status` は JSON、`metrics` は Prometheus text を標準出力へ返します。`metrics` も端末別の失敗を隔離し、部分成功は終了コード0、全体失敗は非0になります。
`exporter` は Linux/macOS の SIGINT / SIGTERM、Windows の Ctrl+C / Ctrl+Break で新規接続の受付を止め、処理中のリクエストを終了して停止します。

## 開発と検証

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets --all-features
cargo build --release --locked
```

Rust テストはローカル HTTP mock と仮想時計で API 認証・取得・TTL・待機・エラー・HTTP route を確認します。実機 SwitchBot の操作や性能計測は行いません。
native PR CI と Release の各対象runnerでは共通controllerのarchive・SHA-256・展開済み実行ファイルに加え、ローカルTLS/proxy mockによる設定読込・既存メトリクス・cache・エラー・timeout・処理中のscrapeを含む正常終了を確認します。Windows ARM64とmacOS ARM64もnative実行し、クロスビルドだけの確認とは区別します。
Rust 品質チェックと採番・公開は repo-template の生成物を使用します。version source は `Cargo.toml`、追随する lockfile は `Cargo.lock` とし、[配布設定](.github/release.json)で宣言します。共通 controller の回帰テストは repo-template 側で管理します。製品固有の配布検証は `tests/release_smoke.py` で行います。

Docker は builder と runtime の両方で Alpine Linux / musl を使い、`linux/amd64` と `linux/arm64` に対応します。Rust と Alpine のタグは [Dockerfile](Dockerfile) で管理します。builder は rustls の暗号処理に使う AWS-LC のために C/C++ ビルドツールを含みます。runtime は CA 証明書と timezone data を含み、`Asia/Tokyo`、作業ディレクトリ `/app`、既定 CMD `switchbot-exporter exporter` を設定します。

PR CI は両方の native runner で、外部ネットワークを無効にしたmusl版の統合テストとruntime imageのsmokeを実行します。統合テストはローカルHTTPS・独自CA・proxyも確認します。PR と公開時の起動検査は共通の `tests/docker_smoke.sh` で実行し、BusyBox の sh / nc を使います。ビルド用ツールとテスト用fixtureは配布imageには含みません。

```sh
docker build --check .
docker build --target test .
docker build -t switchbot-exporter:develop .
bash tests/docker_smoke.sh switchbot-exporter:develop
```

リリース分類は [CONTRIBUTING.md](CONTRIBUTING.md)、採番・公開は [docs/release.md](docs/release.md) を参照してください。

## License

MIT。詳細は [LICENSE](LICENSE) を参照してください。
