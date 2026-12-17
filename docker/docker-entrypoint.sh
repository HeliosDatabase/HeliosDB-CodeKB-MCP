#!/bin/sh
# docker-entrypoint.sh — container entrypoint for
# ghcr.io/heliosdatabase/heliosdb-codekb-mcp.
set -eu

BIN=heliosdb-codekb-mcp

# Allow explicit binary invocation (`docker run IMAGE heliosdb-codekb-mcp ...`).
if [ "${1:-}" = "$BIN" ]; then
  shift
fi

# Default to HTTP serve when started with no args or only server flags.
if [ "$#" -eq 0 ]; then
  set -- serve --http "${HELIOS_HTTP_ADDR:-0.0.0.0:8765}"
elif [ "${1#-}" != "$1" ]; then
  case "$1" in
    --version|-V|--help|-h) ;;
    *) set -- serve "$@" ;;
  esac
fi

cmd="${1:-}"
case "$cmd" in
  serve|ingest|status) ;;
  *) exec "$BIN" "$@" ;;
esac

for arg in "$@"; do
  case "$arg" in
    --help|-h) exec "$BIN" "$@" ;;
  esac
done

export XDG_CONFIG_HOME="${XDG_CONFIG_HOME:-/data/config}"
export XDG_DATA_HOME="${XDG_DATA_HOME:-/data/xdg-data}"
export XDG_CACHE_HOME="${XDG_CACHE_HOME:-/data/cache}"
export FASTEMBED_CACHE_DIR="${FASTEMBED_CACHE_DIR:-$XDG_CACHE_HOME/models}"
kb_dir="${HELIOS_KB_DIR:-/data/kb}"
src_default="${HELIOS_SOURCE:-/workspace}"

mkdir -p "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_CACHE_HOME" "$FASTEMBED_CACHE_DIR" "$kb_dir" 2>/dev/null || {
  echo "entrypoint: error: cannot write to /data (check volume ownership for uid $(id -u))." >&2
  exit 1
}

has_source=0
src=""
http_addr=""
prev=""
for arg in "$@"; do
  case "$prev" in
    --source) has_source=1; src="$arg" ;;
    --http) http_addr="$arg" ;;
  esac
  case "$arg" in
    --source=*) has_source=1; src="${arg#--source=}" ;;
    --http=*) http_addr="${arg#--http=}" ;;
  esac
  prev="$arg"
done

if [ "$cmd" = "serve" ] || [ "$cmd" = "ingest" ]; then
  if [ "$has_source" -eq 0 ]; then
    src="$src_default"
    set -- "$@" --source "$src"
  fi
fi

if [ -n "$src" ]; then
  if [ ! -d "$src" ]; then
    echo "entrypoint: error: source directory '$src' does not exist." >&2
    exit 1
  fi
  cfg_file="$XDG_CONFIG_HOME/heliosdb-codekb-mcp/config.toml"
  # Redirect init output to stderr so stdio MCP stdout stays pure JSON-RPC.
  if [ ! -f "$cfg_file" ] || ! grep -Fq "\"$src\"" "$cfg_file"; then
    "$BIN" init --source "$src" --mode hybrid --kb "$kb_dir" >&2
  fi
fi

if [ "$cmd" = "serve" ] && [ "${HELIOS_AUTO_INGEST:-0}" = "1" ] && [ ! -f "$kb_dir/CURRENT" ]; then
  "$BIN" ingest --source "$src" >&2
fi

if [ "$cmd" = "serve" ] && [ -n "$http_addr" ]; then
  case "$http_addr" in
    127.0.0.1:*|localhost:*|\[::1\]:*) ;;
    *) export HELIOS_ALLOW_NON_LOOPBACK_HTTP="${HELIOS_ALLOW_NON_LOOPBACK_HTTP:-1}" ;;
  esac
fi

exec "$BIN" "$@"
