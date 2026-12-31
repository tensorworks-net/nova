[ "$(id -u)" = 0 ] || { echo 'Run as root' >&2; exit 1; }
label=net.tensorworks.nova.service
plist=/Library/LaunchDaemons/$label.plist
base=/Library/TensorworksNova
if [ "$1" = install ]; then
    user=$3
    case "$user" in ''|-*|*[!a-zA-Z0-9_.-]*) exit 1 ;; esac
    [ "$(id -u "$user")" -gt 0 ] || { echo 'Supply an existing non-root user' >&2; exit 1; }
fi
if launchctl print "system/$label" >/dev/null 2>&1; then launchctl bootout "system/$label"; fi
if [ "$1" = uninstall ]; then rm -f "$plist" "$base/nova"; exit; fi
install -d -o root -g wheel -m 755 "$base"
install -m 755 "$2" "$base/nova"
install -d -o "$user" -m 700 "$base/profile"
if [ ! -e "$base/master.key" ]; then
    [ ! -e "$base/profile/service-key.id" ] || { echo 'Restore the original master.key' >&2; exit 1; }
    "$base/nova" init-service-key "$base/master.key"
fi
# launchd opens stderr before Nova binds its initially empty profile.
touch "$base/service.log"
chown "$user" "$base/master.key" "$base/service.log"
chmod 600 "$base/master.key" "$base/service.log"
cat >"$plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>$label</string>
<key>UserName</key><string>$user</string>
<key>ProgramArguments</key><array>
<string>$base/nova</string><string>--data-dir</string><string>$base/profile</string>
<string>--master-key-file</string><string>$base/master.key</string><string>serve</string>
</array>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
<key>ThrottleInterval</key><integer>10</integer>
<key>ExitTimeOut</key><integer>120</integer>
<key>Umask</key><integer>63</integer>
<key>StandardErrorPath</key><string>$base/service.log</string>
</dict></plist>
PLIST
chown root:wheel "$plist"
chmod 644 "$plist"
plutil -lint "$plist"
launchctl bootstrap system "$plist"
