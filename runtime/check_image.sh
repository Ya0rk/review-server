set -eu
mkdir -p "$HOME" "$CODEX_HOME"
command -v git >/dev/null
command -v jq >/dev/null
python3 -I -c 'import sys; sys.exit(not hasattr(sys.flags, "safe_path"))'
codex exec --help >/dev/null
codex --version
