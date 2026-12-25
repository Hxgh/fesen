set -eu
label=io.fesen.client.netd
/bin/launchctl bootout "system/$label" 2>/dev/null || true
i=0
while /bin/launchctl print "system/$label" >/dev/null 2>&1; do
  i=$((i + 1))
  [ "$i" -lt 20 ] || exit 1
  /bin/sleep 0.1
done
/bin/rm -f "/Library/LaunchDaemons/$label.plist" "/Library/PrivilegedHelperTools/$label" "/var/run/$label.sock"
resolver=/etc/resolver/fesen
if [ ! -L /etc/resolver ] && [ -f "$resolver" ] && [ ! -L "$resolver" ] &&
   [ "$(/usr/bin/head -n 1 "$resolver")" = '# managed by fesen netd' ]; then
  /bin/rm -f "$resolver"
fi
