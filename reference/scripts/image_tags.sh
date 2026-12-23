#!/usr/bin/env bash
# What to call the container image of a release: `git tag | image_tags.sh v0.4.1`
#
#   v0.4.1        0.4.1, and 0.4 and latest if no newer version has them
#   v1.2.3        1.2.3, 1.2, 1, latest, likewise
#   v0.5.0-rc.1   0.5.0-rc.1 only: nobody gets a trial version without asking for it
#
# So a fix to an old version moves only the names of that version.
set -euo pipefail

tag="${1:?usage: git tag | image_tags.sh <tag>}"
if ! [[ "$tag" =~ ^v([0-9]+)\.([0-9]+)\.([0-9]+)(-[0-9A-Za-z.-]+)?$ ]]; then
  echo "image_tags: '$tag' is not a version like v1.2.3 or v1.2.3-rc.1" >&2
  exit 1
fi
major="${BASH_REMATCH[1]}" minor="${BASH_REMATCH[2]}" trial="${BASH_REMATCH[4]}"
echo "${tag#v}"
[ -z "$trial" ] || exit 0

all="$({ cat; echo "$tag"; } | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' | sort -V)"
# Whether no version that starts like this is newer.
newest() { [ "$(grep -E "^v$1" <<<"$all" | tail -n 1)" = "$tag" ]; }

if newest "$major\.$minor\."; then echo "$major.$minor"; fi
# Before 1.0 any minor version may break things, so there is no "0".
if [ "$major" != 0 ] && newest "$major\."; then echo "$major"; fi
if newest ""; then echo latest; fi
