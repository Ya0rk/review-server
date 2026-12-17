# 在服务器 B 部署 review-server

## 所需环境

- 用有 sudo 权限的普通用户直接 SSH 登录，支持 systemd 用户服务、cgroup v2 和 rootless Podman。默认并发 1，每个审查容器上限 2 核、4 GiB，主机建议至少 4 核、8 GiB。
- B 有固定内网 IPv4，防火墙或安全组仅放行 bot 服务器 A 到 B 的 TCP 18443。B 能访问 GitHub 及其 API、Rust 下载源、crates.io 和 Docker Hub，容器能访问 ChatGPT/Codex。
- 准备可用 Codex 的 ChatGPT 账号、可用的模型 ID 和浏览器。登录时需完成设备授权。B 使用本地 SQLite，GitHub 凭据、Webhook、PostgreSQL 和团队名单均由 A 管理。
- A 是部署triagebot的阿里云服务器，需要确保A B能够访问：
```
A服务器ip: 47.84.55.96
user: ecs-user
```

## 职责划分

```
                 GitHub
                   │
             Webhook / API
                   │
                   ▼
        ┌─────────────────────┐
        │ 服务器 A.            │
        │ triagebot           │
        │ PostgreSQL          │
        │ GitHub Token        │
        │ 审查人员白名单        │
        └──────────┬──────────┘
                   │
           HTTPS TCP 18443
           提交任务、轮询结果
                   │
                   ▼
        ┌─────────────────────┐
        │ 服务器 B.            │
        │ review-server       │
        │ Rootless Podman     │
        │ Codex               │
        │ Asterinas 审查工具   │
        │ SQLite 任务队列      │
        └─────────────────────┘
```

## 1. 在 B 安装依赖

```bash
sudo apt update
sudo apt install -y build-essential clang libclang-dev cmake pkg-config \
  git curl ca-certificates openssl jq iproute2 util-linux dbus-user-session \
  podman uidmap slirp4netns fuse-overlayfs
sudo loginctl enable-linger "$(id -un)"
```

## 2. 解压并启动

把 `review-server-b.tar.gz` 上传到 B 的家目录。将最后一行的 IP 换成 **B 本机网卡上 A 能访问的地址**，模型名换成账号可用的实际 ID。用同一个普通用户执行，按终端提示在浏览器完成登录。

```bash
mkdir -p ~/review
tar -xzf ~/review-server-b.tar.gz -C ~/review
cd ~/review/review-server
bash deploy/setup-b.sh 10.0.0.12 '替换为模型ID'
```

其中：

- 10.0.0.12 替换为服务器 B 本机网卡上、服务器 A 能够访问的内网 IP。
- 实际模型ID 替换为可使用的模型：asterinas镜像中codex version=0.160.0，推荐使用gpt-6.1-sol
- 按终端提示，在浏览器完成 Codex 设备授权。

脚本安装 Rust 工具链 `nightly-2026-11-16`、编译服务、下载 [Asterinas 审查工具](https://github.com/asterinas/asterinas/tree/main/.agents/skills/aster-code-review) 和固定版本镜像，生成证书与口令，仅允许目标仓库 `asterinas/asterinas`，并启用用户服务。登录中断可重跑最后一行，已有 `~/review/review-runtime/server.toml` 会保留。

部署完成后的目录结构如下：

```
~/review/
├── review-server/        # 服务端源码和编译产物
├── asterinas/            # 审查工具和编码规范
└── review-runtime/
    ├── server.toml       # 服务配置
    ├── server.crt        # HTTPS 证书
    ├── server.key        # HTTPS 私钥
    ├── bearer            # A、B 通信口令
    ├── login/            # Codex 登录凭据
    └── state/            # SQLite、缓存和审查结果
```

以下数据各自保留：

| 数据 | 保存位置 | 是否需要同步 |
|---|---|---|
| GitHub Token | A | 否 |
| GitHub Webhook Secret | A | 否 |
| PostgreSQL 数据库 | A | 否 |
| team.toml 白名单 | A | 否 |
| server.key 私钥 | B | 否 |
| Codex 登录凭据 | B | 否 |
| ChatGPT 账号密码 | B 管理员自行保管 | 否 |
| SQLite 任务数据库 | B | 否 |
| Git 仓库缓存 | B | 否 |

## 3. 验收并交接

```sh
systemctl --user status review-server.service

~/review/review-server/target/release/review-server \
  status --config ~/review/review-runtime/server.toml
```

确认返回结果中包含：

```
{
  "pause_reason": null,
  "job_limit": 1,
  "queued": 0,
  "running": 0
}
```

通过 SSH 等安全渠道交给 A 管理员以下三项：

- `https://<B的内网IPv4>:18443`，地址与初始化时一致
- `~/review/review-runtime/server.crt`，证书有效期 365 天
- `~/review/review-runtime/bearer`，作为密钥传输和保存

`server.key`、`login/` 和 `state/` 只留在 B。A 接入后，用一个真实 PR 确认能返回审查报告，才算完成模型验证。

需要排查时，在 B 执行以下命令。

```bash
journalctl --user -u review-server.service -n 50 --no-pager
~/review/review-server/target/release/review-server status --config ~/review/review-runtime/server.toml
```
