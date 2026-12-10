#!/bin/sh
# Fake rclone for tests. Prints canned JSON. Needs no network.
# Usage: fake-rclone.sh --config <file> <command...>
# It logs its arguments to calls.log next to the config file.
[ "$1" = "--config" ] || { echo "missing --config" >&2; exit 2; }
cfg="$2"
shift 2
log="$(dirname "$cfg")/calls.log"
done_json='{"State":"","Option":null,"Error":"","Result":""}'

case "$1 $2" in
"obscure -")
  # rot13 stands in for the real obscure. The input comes from stdin only.
  echo "obscure" >>"$log"
  read -r plain
  printf '%s\n' "$plain" | tr 'a-zA-Z' 'n-za-mN-ZA-M'
  ;;
"config delete")
  echo "$*" >>"$log"
  shift 2
  [ "$1" = "--" ] && shift
  n="$1"
  # Remove the [name] section, like real rclone.
  awk -v n="$n" '$0 == "[" n "]" { skip = 1; next } /^\[/ { skip = 0 } !skip' "$cfg" >"$cfg.tmp" &&
    mv "$cfg.tmp" "$cfg"
  ;;
listremotes*)
  echo "listremotes" >>"$log"
  sed -n 's/^\[\(.*\)\]$/\1:/p' "$cfg"
  ;;
"config create")
  echo "$*" >>"$log"
  [ -n "${RCLONE_CONFIG_REVRY_DRIVE_CLIENT_ID:-}" ] &&
    echo "env_drive_client_id=$RCLONE_CONFIG_REVRY_DRIVE_CLIENT_ID" >>"$log"
  [ -n "${RCLONE_CONFIG_REVRY_DRIVE_CLIENT_SECRET:-}" ] &&
    echo "env_drive_client_secret=set" >>"$log"
  printf '[%s]\ntype = %s\n' "$3" "$4" >>"$cfg"
  case "$4" in
  drive|dropbox|onedrive)
    cat <<JSON
{"State":"*oauth-islocal,,,","Option":{"Name":"config_is_local","Default":true,"DefaultStr":"true","Examples":[{"Value":"true","Help":"Yes"},{"Value":"false","Help":"No"}],"Type":"bool"},"Error":"","Result":""}
JSON
    ;;
  *) echo "$done_json" ;;
  esac
  ;;
"config update")
  echo "$*" >>"$log"
  remote="$3"
  state=""; result=""; prev=""
  for a in "$@"; do
    [ "$prev" = "--state" ] && state="$a"
    [ "$prev" = "--result" ] && result="$a"
    prev="$a"
  done
  case "$state" in
  "*oauth-islocal,,,")
    if [ "$result" = "true" ]; then
      echo "2026/12/08 03:38:03 NOTICE: If your browser doesn't open automatically go to the following link: http://127.0.0.1:53682/auth?state=abc123" >&2
      echo "2026/12/08 03:38:03 NOTICE: Waiting for code..." >&2
      sleep 0.2
      if [ "$remote" = "revry_onedrive" ]; then
        cat <<JSON
{"State":"*choose,,,","Option":{"Name":"config_type","Default":"onedrive","DefaultStr":"onedrive","Examples":[{"Value":"onedrive","Help":"OneDrive Personal or Business"}],"Type":"string"},"Error":"","Result":""}
JSON
      else
        echo "$done_json"
      fi
    else
      cat <<JSON
{"State":"*oauth-authorize,,,","Option":{"Name":"config_token","Default":"","DefaultStr":"","Type":"string"},"Error":"","Result":""}
JSON
    fi
    ;;
  *) echo "$done_json" ;;
  esac
  ;;
"lsd "*)
  target=""
  for a in "$@"; do target="$a"; done
  case "$target" in
  *bad*) echo "Failed to lsd: connection refused" >&2; exit 3 ;;
  *) echo "          -1 2026-12-08 00:00:00        -1 clips" ;;
  esac
  ;;
"copyto "*)
  shift
  while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do shift; done
  [ "$1" = "--" ] && shift
  src="$1"
  dest="$2"
  case "$src" in
  *fail*)
    echo '{"level":"error","msg":"permission denied","source":"x"}' >&2
    exit 1
    ;;
  esac
  echo "copyto $dest" >>"$log"
  echo "pid $$" >>"$log"
  case "$src" in
  *slow*)
    # Report slowly for about 6 s, so a test can cancel.
    i=1
    while [ "$i" -le 20 ]; do
      echo "{\"level\":\"info\",\"msg\":\"stats\",\"stats\":{\"bytes\":$((i * 50)),\"totalBytes\":1000,\"speed\":100.0,\"eta\":1}}" >&2
      sleep 0.3
      i=$((i + 1))
    done
    exit 0
    ;;
  *nonutf8*)
    printf 'non-utf8 \377\376 line\n' >&2
    ;;
  esac
  echo '{"level":"info","msg":"start","source":"x"}' >&2
  echo '{"level":"info","msg":"stats","stats":{"bytes":500,"totalBytes":1000,"speed":250.5,"eta":2}}' >&2
  echo '{"level":"info","msg":"stats","stats":{"bytes":1000,"totalBytes":1000,"speed":300.0,"eta":null}}' >&2
  ;;
*) echo "unexpected: $*" >&2; exit 2 ;;
esac
