# Switchbot Exporter

SwitchBot API のステータスを Prometheus に公開する Rust 製 exporter です。
`GET /metrics` で battery、humidity、temperature、CO2、voltage、weight、electric current を取得できます。

## ドキュメント

- [バイナリの導入・設定・停止](docs/native-distribution.md)
- [Exporter 仕様](docs/exporter.md)
- [設定](docs/configuration.md)
- [旧キャッシュ設定からの移行](docs/migration.md)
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

環境変数・proxy・独自 CA の詳細は「設定」、CLI の開発・起動方法は「開発・検査・配布」を参照してください。
