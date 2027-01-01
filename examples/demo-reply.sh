#!/bin/sh
set -eu
case "${1:-}" in
  --version) printf '%s\n' '0.0.0 (Demo)' ; exit 0 ;;
  --print) ;;
  *) exit 64 ;;
esac
exec /usr/bin/env -i /usr/bin/bwrap --unshare-all --die-with-parent --new-session \
  --clearenv --setenv PATH /usr/bin:/bin \
  --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib \
  --symlink usr/lib64 /lib64 --dev /dev --proc /proc --tmpfs /tmp --chdir /tmp \
  /bin/sh -ec '
    test -z "${TELEGRAM_BOT_TOKEN+x}${KAGE_V3_DATA_DIR+x}"
    test ! -e /home
    cat >/dev/null
    printf "%s\n" "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Demo received\"}]}}"
    printf "%s\n" "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"Demo received\",\"session_id\":\"demo\"}"
  '
