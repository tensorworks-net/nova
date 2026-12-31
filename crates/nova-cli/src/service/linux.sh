[ "$(id -u)" = 0 ] || { echo 'Run as root' >&2; exit 1; }
unit=/etc/systemd/system/tensorworks-nova.service
base=/var/lib/tensorworks-nova
bin=/usr/local/lib/tensorworks-nova/nova
if [ "$1" = uninstall ]; then
    systemctl disable --now tensorworks-nova.service
    rm -f "$unit" "$bin"
    systemctl daemon-reload
    exit
fi
if ! id tensorworks-nova >/dev/null 2>&1; then
    useradd --system --user-group --home-dir "$base" --shell /usr/sbin/nologin tensorworks-nova
fi
install -d -m 755 -o root -g root "$(dirname "$bin")" "$base"
install -m 755 "$2" "$bin.new"
mv -f "$bin.new" "$bin"
install -d -m 700 -o tensorworks-nova -g tensorworks-nova "$base/profile"
if [ ! -e "$base/master.key" ]; then
    [ ! -e "$base/profile/service-key.id" ] || { echo 'Restore the original master.key' >&2; exit 1; }
    "$bin" init-service-key "$base/master.key"
fi
chown tensorworks-nova:tensorworks-nova "$base/master.key"
chmod 600 "$base/master.key"
cat >"$unit" <<'UNIT'
[Unit]
Description=Tensorworks Nova
After=network.target

[Service]
Type=notify
TimeoutStartSec=300
User=tensorworks-nova
Group=tensorworks-nova
UMask=0077
ExecStart=/usr/local/lib/tensorworks-nova/nova --data-dir /var/lib/tensorworks-nova/profile --master-key-file /var/lib/tensorworks-nova/master.key serve
Restart=on-failure
RestartSec=10
TimeoutStopSec=120
NoNewPrivileges=yes
PrivateTmp=yes
ProtectSystem=full

[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable tensorworks-nova.service
systemctl restart tensorworks-nova.service
