#!/usr/bin/env bash
# 仅在 B 端用服务账号首次安装。可在登录中断后重新执行。
set -euo pipefail
umask 077

fail() { echo "$*" >&2; exit 1; }
[[ $EUID != 0 ]] || fail "请用普通用户登录 B，不要用 sudo 运行脚本。"
[[ $# == 2 ]] || fail "用法  bash deploy/setup-b.sh B内网IPv4 Codex模型ID"
ip=$1
model=$2
ip -o -4 addr show | awk '{print $4}' | cut -d/ -f1 | grep -Fx -- "$ip" >/dev/null ||
    fail "请填写 B 本机网卡上可供 A 访问的 IPv4 地址。"
[[ $model =~ ^[a-zA-Z0-9._/-]+(:[a-zA-Z0-9._/-]+)*$ ]] || fail "请填写实际模型 ID。"
[[ $(podman info --format '{{.Host.Security.Rootless}}') == true ]] || fail "需要 rootless Podman。"
systemctl --user show --property=Version --value >/dev/null
if systemctl --user is-active --quiet review-server.service; then
    fail "review-server 已在运行，无需重新初始化。"
fi

cd "$HOME/review/review-server"
cfg=../review-runtime/server.toml
bin=./target/release/review-server
if [[ ! -d ../asterinas ]]; then
    git clone --depth 1 --branch main https://github.com/asterinas/asterinas.git ../asterinas
fi
test -x ../asterinas/.agents/skills/aster-code-review/aster_code_review.sh ||
    fail "请检查 asterinas 中的 aster_code_review.sh 是否存在并可执行。"
test -d ../asterinas/book/src/to-contribute/coding-guidelines || fail "缺少 Asterinas 编码规范目录。"

if [[ ! -f $cfg ]]; then
    repo_id=$(curl -fsS --retry 2 https://api.github.com/repos/asterinas/asterinas |
        jq -er 'select(.full_name == "asterinas/asterinas") | .id | numbers')
    bash deploy/init.sh "$ip" ../review-runtime
    sed -i -e "s|REPLACE_WITH_MODEL|$model|" \
           -e "s|REPLACE_WITH_NUMERIC_ID|$repo_id|" \
           -e 's|OWNER/REPO|asterinas/asterinas|g' "$cfg"
else
    echo "沿用已有 $cfg 和证书，脚本参数仅用于首次生成配置。"
    grep -Fqx "listen = \"$ip:18443\"" "$cfg" || fail "现有地址与参数不同，请核对配置及证书。"
fi

export PATH="$HOME/.cargo/bin:$PATH"
toolchain=nightly-2026-11-16
if ! command -v rustup >/dev/null; then
    curl --proto '=https' --tlsv1.2 -fsS https://sh.rustup.rs |
        sh -s -- -y --profile minimal --default-toolchain none --no-modify-path
fi
rustup toolchain install "$toolchain" --profile minimal
rustup run "$toolchain" cargo build --release --locked --target-dir target
image=$(awk -F'"' '/^image = / {print $2}' "$cfg")
podman image exists "$image" || podman pull "$image"
if [[ ! -s ../review-runtime/login/auth.json ]]; then
    "$bin" login --config "$cfg"
fi

unit_dir="$HOME/.config/systemd/user"
mkdir -p "$unit_dir"
sed 's|/service/review|%h/review|g' deploy/review-server.service > "$unit_dir/review-server.service"
systemctl --user daemon-reload
systemctl --user enable --now review-server.service

for attempt in {1..60}; do
    if "$bin" status --config "$cfg" 2>/dev/null; then
        echo "B 端接口可用  https://$ip:18443"
        exit 0
    fi
    sleep 1
done
journalctl --user -u review-server.service -n 30 --no-pager
fail "B 端接口尚未就绪，请检查上方日志。"
