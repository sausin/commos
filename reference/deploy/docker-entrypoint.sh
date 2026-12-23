#!/bin/sh
# Start CommOS in a container. The first time, write a configuration that works: the address phones reach
# this computer at, and a password for the dashboard. Later, and if you bring a pbx.yaml of your own
# (mounted at /etc/commos/pbx.yaml), it only starts.
#
#   COMMOS_MEDIA_IP    this computer's address on the phones' network, if the one found is wrong
#   COMMOS_HTTP_PORT   the dashboard's port (8080)
#   COMMOS_SOUNDS=0    do not download the voice prompts (a tone is played instead)
set -eu

# `docker run commos --version`, or some other program.
case "${1:-}" in
  -*) exec commosd "$@" ;;
  ?*) exec "$@" ;;
esac

data=/var/lib/commos
own=/etc/commos/pbx.yaml
config="$data/pbx.yaml"
port="${COMMOS_HTTP_PORT:-8080}"
umask 077

if [ -e "$own" ]; then
  exec commosd --config "$own"
fi
if ! [ -w "$data" ]; then
  echo "commos: cannot write to $data. If you mounted a folder there: chown 10001 <that folder>" >&2
  exit 1
fi

# The address other computers on the network see.
ip="${COMMOS_MEDIA_IP:-}"
[ -n "$ip" ] || ip="$(ip -4 route get 192.0.2.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p' | head -n 1)"

if ! [ -e "$config" ]; then
  [ -n "$ip" ] || { echo "commos: cannot tell this computer's address; set COMMOS_MEDIA_IP" >&2; exit 1; }
  LC_ALL=C tr -dc 'A-Za-z0-9' < /dev/urandom | head -c 20 > "$data/admin_password"
  cat > "$config.new" <<EOF
# CommOS configuration, written on the first start of the container. Yours to change; most of it can also
# be changed in the dashboard, under Settings, which wins over this file.
listen: "0.0.0.0:$port"
sip_listen: "0.0.0.0:5060"
# Phones send their sound here: this computer's address on their network.
media_ip: "$ip"
data_dir: "$data"
admin_password:
  ref_uri: "file://$data/admin_password"
EOF
  mv "$config.new" "$config"
  cat <<EOF

  CommOS is ready to be set up.

    Dashboard   http://$ip:$port/dashboard
    User        admin
    Password    $(cat "$data/admin_password")

EOF
elif [ -n "${COMMOS_MEDIA_IP:-}" ]; then
  # Given anew each time, so that it can be corrected.
  sed -i "s|^media_ip:.*|media_ip: \"$ip\"|" "$config"
fi

case "$ip" in
  172.1[6-9].* | 172.2[0-9].* | 172.3[01].*)
    [ -n "${COMMOS_MEDIA_IP:-}" ] || cat >&2 <<EOF
commos: $ip looks like an address inside Docker, which phones cannot reach. Calls would have no sound.
commos: Run the container with --network host (on Linux), or set COMMOS_MEDIA_IP.
EOF
    ;;
esac

# Voice prompts ("please leave a message") are the Asterisk project's, and not in the image. They are read
# when they are needed, so nothing has to wait for them.
sounds="$data/sounds/en"
if [ "${COMMOS_SOUNDS:-1}" != 0 ] && ! [ -e "$sounds/vm-intro.ulaw" ]; then
  (
    new="$data/sounds/.new"
    rm -rf "$new" && mkdir -p "$new" "$sounds"
    for from in downloads.asterisk.org downloads.digium.com; do
      if wget -q -T 20 -O "$new/pack.tar.gz" \
        "https://$from/pub/telephony/sounds/asterisk-core-sounds-en-ulaw-current.tar.gz"; then
        tar -xzf "$new/pack.tar.gz" -C "$sounds" && rm -rf "$new" && exit 0
      fi
    done
    rm -rf "$new"
    echo "commos: could not download the voice prompts; callers hear a tone instead. Tried again next time." >&2
  ) &
fi

exec commosd --config "$config"
