#!/usr/bin/env bash
# Start a container image the way the README says, and see that it works: image_test.sh <image> [version]
# Uses the host's network, so ports 8089 (and 5060, if free) of this computer.
set -euo pipefail
image="${1:?usage: image_test.sh <image> [version]}"
want="${2:-}"
name="commos-image-test-$$"
port=8089
trap 'docker rm -f "$name" >/dev/null 2>&1 || true; docker volume rm "$name" >/dev/null 2>&1 || true' EXIT
fail() { echo "FAIL  $1" >&2; docker logs "$name" 2>&1 | tail -n 30 >&2 || true; exit 1; }
start() {
  docker run -d --name "$name" --network host --read-only --cap-drop ALL --security-opt no-new-privileges \
    -e COMMOS_HTTP_PORT=$port -e COMMOS_SOUNDS=0 -v "$name:/var/lib/commos" "$image" >/dev/null
  for _ in $(seq 50); do
    curl -fsS "http://127.0.0.1:$port/readyz" >/dev/null 2>&1 && return
    sleep 0.2
  done
  fail "it does not start"
}

said="$(docker run --rm "$image" --version)"
echo "ok    $said"
[ -z "$want" ] || [[ " $said " == *" $want "* ]] || fail "expected version $want"

start
password="$(docker logs "$name" 2>&1 | sed -n 's/^ *Password *//p')"
[ "${#password}" = 20 ] || fail "no password was given"
code() { curl -s -o /dev/null -w '%{http_code}' "$@" "http://127.0.0.1:$port/dashboard"; }
[ "$(code)" = 401 ] || fail "the dashboard is open to everybody"
[ "$(code -u "admin:$password")" = 200 ] || fail "the password does not open the dashboard"
echo "ok    starts, without privileges, and asks for the password"
docker exec "$name" sh -c 'eval "wget -q -O /dev/null http://127.0.0.1:$COMMOS_HTTP_PORT/livez"' || fail "health check"
[ "$(docker exec "$name" id -u)" = 10001 ] || fail "runs as somebody else"

docker stop -t 20 "$name" >/dev/null
[ "$(docker inspect -f '{{.State.ExitCode}}' "$name")" = 0 ] || fail "does not stop cleanly"
docker rm "$name" >/dev/null
start
[ "$(code -u "admin:$password")" = 200 ] || fail "a new container forgot the password"
docker logs "$name" 2>&1 | grep -q "Password" && fail "it set itself up twice"
echo "ok    stops cleanly, and a new container goes on with the same data"
echo "IMAGE TEST PASS  $(docker image inspect -f '{{.Size}}' "$image" | awk '{printf "%.1f MB", $1/1e6}')"
