#!/usr/bin/env bash
set -euo pipefail
umask 077
export HOME=/work/home GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
export PYTHONSAFEPATH=1 PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=/work/repo/.agents/skills/aster-code-review
python3 -I -c 'import sys; sys.exit(not hasattr(sys.flags,"safe_path"))'
mkdir -p "$HOME" /work/result /work/profile
cd /work/repo
prepare_checkout /snapshot.bundle "$1" "$2" "$3"
export ACR_GUIDELINE_ROOT=/opt/review-policy
export ACR_AGENT_PROFILE=/work/profile
export CODEX_HOME=/work/codex
mkdir -p "$CODEX_HOME"
printf '%s\n' '{"command":["codex","exec","{prompt}"]}' > "$ACR_AGENT_PROFILE/profile.json"
test -s /run/review-login/auth.json
install -m 600 /run/review-login/auth.json "$CODEX_HOME/auth.json"
cat > "$CODEX_HOME/config.toml" <<CONFIG
model = "$REVIEW_MODEL"
approval_policy = "never"
sandbox_mode = "danger-full-access"
web_search = "disabled"
forced_login_method = "chatgpt"
cli_auth_credentials_store = "file"
[shell_environment_policy]
ignore_default_excludes = true
include_only = ["PATH", "HOME", "USER", "LANG", "LC_*", "TERM", "TMPDIR", "GIT_CONFIG_*", "CODEX_HOME", "ACR_*", "PYTHONSAFEPATH", "PYTHONDONTWRITEBYTECODE", "PYTHONPATH", "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "no_proxy"]
CONFIG
agent_status=0
run_review_tool "$4" "$2" /work/result/review.md > /work/agent.log 2>&1 || agent_status=$?
case "$agent_status" in
    0|75|77) exit "$agent_status" ;;
esac

# Only a complete final error can pause the queue. Earlier output may quote code.
LC_ALL=C exec awk '
    /[^[:space:]]/ { last = $0 }
    END {
        last = tolower(last)
        if (last ~ /^error:[[:space:]]*(insufficient_quota|usage_limit_reached|rate_limit_exceeded)[[:space:]]*$/) exit 75
        if (last ~ /^error:[[:space:]]*(refresh_token_reused|refresh_token_expired|invalid_grant|token_expired|401 unauthorized)[[:space:]]*$/) exit 77
        exit 1
    }
' /work/agent.log
