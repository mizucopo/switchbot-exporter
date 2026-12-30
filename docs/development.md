# 開発・検査・配布

リポジトリルートから実行します。

## Rust 品質検査

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets --all-features
cargo build --release --locked
```

Rust テストはローカル HTTP mock と仮想時計で API 認証・取得・TTL・待機・エラー・HTTP route を確認します。実機 SwitchBot の操作や性能計測は行いません。
native PR CI と Release の各対象runnerでは共通controllerのarchive・SHA-256・展開済み実行ファイルに加え、ローカルTLS/proxy mockによる設定読込・既存メトリクス・cache・エラー・timeout・処理中のscrapeを含む正常終了を確認します。Windows ARM64とmacOS ARM64もnative実行し、クロスビルドだけの確認とは区別します。
Rust 品質チェックと採番・公開は repo-template の生成物を使用します。version source は `Cargo.toml`、追随する lockfile は `Cargo.lock` とし、[配布設定](../.github/release.json)で宣言します。共通 controller の回帰テストは repo-template 側で管理します。製品固有の配布検証は `tests/release_smoke.py` で行います。

## Docker の構成と検査

Docker は builder と runtime の両方で Alpine Linux / musl を使い、`linux/amd64` と `linux/arm64` に対応します。Rust と Alpine のタグは [Dockerfile](../Dockerfile) で管理します。builder は rustls の暗号処理に使う AWS-LC のために C/C++ ビルドツールを含みます。runtime は CA 証明書と timezone data を含み、`Asia/Tokyo`、作業ディレクトリ `/app`、既定 CMD `switchbot-exporter exporter` を設定します。

PR CI は両方の native runner で、外部ネットワークを無効にしたmusl版の統合テストとruntime imageのsmokeを実行します。統合テストはローカルHTTPS・独自CA・proxyも確認します。PR と公開時の起動検査は共通の `tests/docker_smoke.sh` で実行し、BusyBox の sh / nc を使います。ビルド用ツールとテスト用fixtureは配布imageには含みません。

```sh
docker build --check .
docker build --target test .
docker build -t switchbot-exporter:develop .
bash tests/docker_smoke.sh switchbot-exporter:develop
```

リリース分類と採番・公開の詳細は、下記の関連文書を参照してください。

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
停止方法は [バイナリの導入・設定・停止](native-distribution.md) を参照してください。

## 関連文書

- [開発時の作業範囲と確認手順](../AGENTS.md)
  - [プロジェクト固有の開発要件](../.codex/project.md)
  - [用語と設計の参照先](agents/domain.md)
  - [共通スキルの選び方](agents/skills.md)
  - [README と詳細文書の整理](agents/readme.md)
- [Issue の選定と着手条件](agents/issue-tracker.md)
  - [ラベルの用途・保留条件](agents/triage-labels.md)
- [Rust の品質チェック](../.codex/languages/rust.md)
  - [言語ツールと製品設定の境界](language-configuration.md)
- [セキュリティ検査](security-checks.md)
- [Docker のビルド入力](docker-build-context.md)
- [Rust の共通品質・配布設定](native-distribution-configuration.md)
  - [ネイティブ PR 検証](native-pr-checks.md)
- [PR とリリース分類](../CONTRIBUTING.md)
  - [コミットする差分の確認](agents/commits.md)
  - [PR 本文のひな形](../.github/pull_request_template.md)
  - [既存コミットからの PR 作成](agents/create-pr.md)
  - [必須 CI と Codex レビューの確認](agents/codex-review.md)
  - [採番・公開](release.md)
