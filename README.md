# review-server（服务器 B）

本目录是独立 Rust 工程，可单独复制和编译。`runtime/` 脚本编入二进制。运行时需要 rootless Podman、Git、Bash、`flock`、`timeout` 和受信任的审查工具。无需 triagebot 源码、GitHub PAT 或 PostgreSQL。

示例布局：`/service/review/` 下并列放 `review-server/`、`asterinas/`、`review-runtime/`（首次初始化创建）。用非 root 服务用户执行：

```bash
cd /service/review/review-server
cargo +nightly-2026-11-16 test --locked
cargo +nightly-2026-11-16 build --release --locked
bash deploy/init.sh 10.0.0.12 ../review-runtime
```

把 IP 换成 B 的内网地址，只允许 A 访问 TCP `18443`。初始化需要 OpenSSL，只运行一次。编辑 `../review-runtime/server.toml` 中的 `model` 和 `[repositories]`，用 `podman pull` 预拉取 `image` 指定的固定摘要。相对路径基于 TOML 所在目录。默认受信任工具在 `../asterinas`。

`image` 可填写仓库摘要，也可填写本机完整镜像 ID。测试本机构建的镜像时，可用 `podman image inspect --format '{{.Id}}' IMAGE` 获取 ID，并去掉开头的 `sha256:`，将剩余 64 位十六进制值写入 `server.toml`。本地镜像必须位于运行 `review-server` 的同一 rootless Podman 存储中。可变标签不受支持。

```bash
./target/release/review-server login --config ../review-runtime/server.toml
./target/release/review-server serve --config ../review-runtime/server.toml
```

生产可用 [systemd 用户服务](deploy/review-server.service) 代替前台 `serve`。`status [UUID]`、`cancel UUID`、`resume` 使用同一个 `--config`。重新登录须先停服务。仅将 `server.crt` 和 `bearer` 安全分发给 A，私钥、登录和队列留在 B。

## 可选配置

下列设置都有默认值。需要修改时，在 `server.toml` 的 `[tls]` 之前添加对应项。旧配置中显式填写的值继续生效。

| 配置 | 默认值 | 用途 |
|---|---|---|
| `job_limit` | `1` | 同时运行的审查容器数 |
| `queue_limit` | `20` | 抓取、等待和运行中的任务总数上限 |
| `timeout_seconds` | `3600` | 单次审查超时秒数 |
| `token_file` / `state_dir` / `credential` | `"bearer"` / `"state"` / `"login"` | 通信口令、运行状态、专用登录目录 |
| `instance` | `"pr-review"` | Podman 容器归属标签，同机多实例需区分 |
| `proxy` / `network` | 未设置 | HTTP 出口代理、Podman 桥接网络 |
| `log_dir` | 未设置 | 可选容器日志目录，启用后请限制访问并定期轮转 |
| `endpoint` | 从监听地址和 TLS 推导 | B 上管理命令的连接地址 |

私有仓库可在独立的 `[mirrors]` 段配置 `"OWNER/REPO" = "mirrors/repo.git"`。使用内部 CA 签发的证书时，在 `[tls]` 中设置 `ca_file` 供管理命令校验。
