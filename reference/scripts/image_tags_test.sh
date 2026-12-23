#!/usr/bin/env bash
# Offline test of image_tags.sh.
set -euo pipefail
cd "$(dirname "$0")"
failed=0
check() { # <tag> <expected> <existing tags…>
  local tag="$1" want="$2" got
  shift 2
  got="$(printf '%s\n' "$@" | bash image_tags.sh "$tag" | paste -sd' ')"
  if [ "$got" = "$want" ]; then echo "ok    $tag -> $got"; else echo "WRONG $tag -> $got (expected $want)"; failed=1; fi
}
check v0.4.0 "0.4.0 0.4 latest" v0.3.2 v0.4.0
check v0.3.3 "0.3.3 0.3" v0.3.2 v0.4.0 v0.3.3
check v0.10.0 "0.10.0 0.10 latest" v0.9.0 v0.2.0
check v0.5.0-rc.1 "0.5.0-rc.1" v0.4.0
check v0.4.1 "0.4.1 0.4 latest" v0.4.0 v0.5.0-rc.1
check v1.2.3 "1.2.3 1.2 1 latest" v1.2.2 v0.9.0
check v1.1.9 "1.1.9 1.1" v1.2.0 v10.0.0
check v1.0.0 "1.0.0 1.0 1 latest" ""
for bad in 0.4.0 v0.4 vnext 'v1.2.3;id'; do
  if bash image_tags.sh "$bad" </dev/null >/dev/null 2>&1; then echo "WRONG accepted $bad"; failed=1; fi
done
[ "$failed" = 0 ] && echo "IMAGE NAMING PASS"
exit "$failed"
