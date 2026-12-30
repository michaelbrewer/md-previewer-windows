#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ASSETS="$ROOT/assets"
mkdir -p "$ASSETS"

MERMAID_VERSION="11.17.2"
MERMAID_URL="https://cdn.jsdelivr.net/npm/mermaid@${MERMAID_VERSION}/dist/mermaid.min.js"
MERMAID_SHA="581ed7d74bd9048d0e3a91363927d72ef22942d7722546b27f7cc29e35390eb8"

HLJS_VERSION="11.13.0"
HLJS_URL="https://cdn.jsdelivr.net/gh/highlightjs/cdn-release@${HLJS_VERSION}/build/highlight.min.js"
HLJS_SHA="06304a5de1d3fa5b5d4029e6036b083d061e9f023f27e1ee9cc03a504fa92aba"

TMP_FILES=()
cleanup() {
    if [[ ${#TMP_FILES[@]} -gt 0 ]]; then
        rm -f "${TMP_FILES[@]}"
    fi
}
trap cleanup EXIT

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

fetch_verified() {
    local dest="$1"
    local url="$2"
    local expected_sha="$3"

    if [[ -f "$dest" ]]; then
        local current_sha
        current_sha="$(sha256_file "$dest")"
        if [[ "$current_sha" == "$expected_sha" ]]; then
            return 0
        fi
    fi

    echo "Fetching $(basename "$dest")..."
    local tmp="${dest}.tmp.$$"
    TMP_FILES+=("$tmp")
    curl -fsSL --retry 3 --retry-delay 2 "$url" -o "$tmp"
    local actual_sha
    actual_sha="$(sha256_file "$tmp")"
    if [[ "$actual_sha" != "$expected_sha" ]]; then
        echo "Error: SHA-256 mismatch for $(basename "$dest")" >&2
        echo "  expected: $expected_sha" >&2
        echo "  actual:   $actual_sha" >&2
        exit 1
    fi
    mv "$tmp" "$dest"
}

fetch_verified "$ASSETS/mermaid.min.js" "$MERMAID_URL" "$MERMAID_SHA"
fetch_verified "$ASSETS/highlight.min.js" "$HLJS_URL" "$HLJS_SHA"
