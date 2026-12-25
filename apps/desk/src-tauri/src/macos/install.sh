set -eu
src=$1
sha=$2
owner=$3
case "$owner" in ''|*[!0-9]*|0) exit 1;; esac
[ -f "$src" ] && [ ! -L "$src" ] || exit 1
label=io.fesen.client.netd
bin=/Library/PrivilegedHelperTools/$label
plist=/Library/LaunchDaemons/$label.plist
umask 077
/bin/mkdir -p /Library/PrivilegedHelperTools
tmp=$(/usr/bin/mktemp "$bin.XXXXXXXX")
trap '/bin/rm -f "$tmp" "${config:-}"' EXIT
config=$(/usr/bin/mktemp "$plist.XXXXXXXX")
/bin/cat "$src" > "$tmp"
/usr/sbin/chown root:wheel "$tmp"
/bin/chmod 0755 "$tmp"
actual=$(/usr/bin/shasum -a 256 "$tmp")
[ "${actual%% *}" = "$sha" ] || exit 1
/bin/cat > "$config" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>Label</key><string>$label</string>
  <key>ProgramArguments</key><array>
    <string>$bin</string><string>--uid</string><string>$owner</string>
  </array>
  <key>Sockets</key><dict><key>Listeners</key><dict>
    <key>SockPathName</key><string>/var/run/io.fesen.client.netd.sock</string>
    <key>SockPathOwner</key><integer>$owner</integer>
    <key>SockPathMode</key><integer>384</integer>
  </dict></dict>
  <key>RunAtLoad</key><true/>
</dict></plist>
EOF
/usr/sbin/chown root:wheel "$config"
/bin/chmod 0644 "$config"
/usr/bin/plutil -lint "$config"
/bin/launchctl bootout "system/$label" 2>/dev/null || true
i=0
while /bin/launchctl print "system/$label" >/dev/null 2>&1; do
  i=$((i + 1))
  [ "$i" -lt 20 ] || exit 1
  /bin/sleep 0.1
done
[ ! -d "$bin" ] && [ ! -d "$plist" ] || exit 1
/bin/mv -f "$tmp" "$bin"
/bin/mv -f "$config" "$plist"
/bin/launchctl enable "system/$label"
/bin/launchctl bootstrap system "$plist"
