#!/usr/bin/env bash
# openrouter-mcp installer — Linux & macOS
# Usage: curl -fsSL https://raw.githubusercontent.com/mohammadraufzahed/openrouter-mcp/main/install.sh | bash
set -euo pipefail

REPO="mohammadraufzahed/openrouter-mcp"
BIN_NAME="openrouter-mcp"
ENV_FILE="$HOME/.config/openrouter-mcp/env"

die() { echo "error: $*" >&2; exit 1; }
info() { echo "==> $*"; }

usage() {
    cat <<'EOF'
openrouter-mcp installer

Usage: install.sh [options]

Options:
  --version TAG      Install a specific release tag (default: latest)
  --prefix DIR       Install directory (default: ~/.local/bin)
  --no-key           Skip the API key prompt
  --no-config        Skip printing the MCP client config
  -h, --help         Show this help

Environment:
  OPENROUTER_API_KEY  If set, the key prompt is skipped and the value is
                      written to ~/.config/openrouter-mcp/env.
EOF
}

VERSION="latest"
PREFIX="$HOME/.local/bin"
ASK_KEY=1
SHOW_CONFIG=1

while [[ $# -gt 0 ]]; do
    case "$1" in
        --version) VERSION="${2:?--version needs a tag}"; shift 2 ;;
        --prefix) PREFIX="${2:?--prefix needs a dir}"; shift 2 ;;
        --no-key) ASK_KEY=0; shift ;;
        --no-config) SHOW_CONFIG=0; shift ;;
        -h|--help) usage; exit 0 ;;
        *) die "unknown option: $1 (try --help)" ;;
    esac
done

# --- detect platform -------------------------------------------------------
os="$(uname -s)"
arch="$(uname -m)"
case "$os" in
    Linux)  os_name=linux ;;
    Darwin) os_name=macos ;;
    *) die "unsupported OS: $os (Windows: use install.ps1)" ;;
esac
case "$arch" in
    x86_64|amd64)   arch_name=x86_64 ;;
    arm64|aarch64)  arch_name=aarch64 ;;
    *) die "unsupported architecture: $arch" ;;
esac

ext=""
[[ "$os_name" == "macos" && "$arch_name" == "x86_64" ]] && asset="openrouter-mcp-macos-x86_64"
[[ "$os_name" == "macos" && "$arch_name" == "aarch64" ]] && asset="openrouter-mcp-macos-aarch64"
[[ "$os_name" == "linux" && "$arch_name" == "x86_64" ]] && asset="openrouter-mcp-linux-x86_64"
[[ "$os_name" == "linux" && "$arch_name" == "aarch64" ]] && asset="openrouter-mcp-linux-aarch64"

# --- resolve release --------------------------------------------------------
if [[ "$VERSION" == "latest" ]]; then
    url="https://github.com/$REPO/releases/latest/download"
    tag="latest"
else
    url="https://github.com/$REPO/releases/download/$VERSION"
    tag="$VERSION"
fi

for tool in curl sha256sum shasum; do
    command -v "$tool" >/dev/null 2>&1 && have_sum="$tool" && break || true
done
[[ -n "${have_sum:-}" ]] || die "need curl and sha256sum (or shasum)"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

info "Downloading $asset ($tag)"
curl -fsSL --retry 3 -o "$work/$asset" "$url/$asset" || die "download failed: $url/$asset"
curl -fsSL --retry 3 -o "$work/checksums.sha256" "$url/checksums.sha256" || die "checksum file download failed"

# --- verify ---------------------------------------------------------------
expected="$(awk -v f="$asset" '$2 == f {print $1}' "$work/checksums.sha256")"
[[ -n "$expected" ]] || die "no checksum entry for $asset"
if [[ "$have_sum" == "sha256sum" ]]; then
    actual="$(sha256sum "$work/$asset" | awk '{print $1}')"
else
    actual="$(shasum -a 256 "$work/$asset" | awk '{print $1}')"
fi
[[ "$actual" == "$expected" ]] || die "checksum mismatch for $asset"
info "Checksum verified"

# --- install ---------------------------------------------------------------
mkdir -p "$PREFIX"
install -m 0755 "$work/$asset" "$PREFIX/$BIN_NAME"
info "Installed $PREFIX/$BIN_NAME"

case ":$PATH:" in
    *":$PREFIX:"*) ;;
    *) info "NOTE: $PREFIX is not on your PATH. Add: export PATH=\"$PREFIX:\$PATH\"" ;;
esac

# --- API key ---------------------------------------------------------------
if [[ "$ASK_KEY" == "1" ]]; then
    key="${OPENROUTER_API_KEY:-}"
    if [[ -z "$key" && -t 0 ]]; then
        read -rsp "OpenRouter API key (sk-or-...): " key; echo
    fi
    if [[ -n "$key" ]]; then
        mkdir -p "$(dirname "$ENV_FILE")"
        umask 077
        {
            echo "# openrouter-mcp environment — written by install.sh"
            echo "export OPENROUTER_API_KEY='$key'"
        } > "$ENV_FILE"
        chmod 600 "$ENV_FILE"
        info "API key saved to $ENV_FILE"
        info "Add to your shell profile: source \"$ENV_FILE\""
    else
        info "No API key set. Export OPENROUTER_API_KEY or re-run with a key."
    fi
fi

# --- MCP client config ------------------------------------------------------
if [[ "$SHOW_CONFIG" == "1" ]]; then
    cat <<EOF

Add to your MCP client config (Claude Desktop, Cursor, etc.):

{
  "mcpServers": {
    "openrouter": {
      "command": "$PREFIX/$BIN_NAME",
      "env": { "OPENROUTER_API_KEY": "sk-or-..." }
    }
  }
}

Smoke test:  printf '%s\\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}' '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' | OPENROUTER_API_KEY=sk-or-... $BIN_NAME
EOF
fi

info "Done. $BIN_NAME --version to verify."
