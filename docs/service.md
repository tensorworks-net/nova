# Run Nova unattended

Use `nova serve` to keep a collection available, follow updates, maintain
replicas and finish queued downloads. It stays in the foreground. The
optional machine service starts at boot and restarts after failure. Installing
the desktop app alone leaves the service off.

## Install at boot

Installation starts a **new profile**. It uses Nova's defaults, including
public peer discovery, BitTorrent and UPnP. If you need a private network,
configure a separate [foreground profile](#run-under-your-own-supervisor)
before its first network start and use your own supervisor.

Run the commands below as an administrator. Use the same profile path on
every management command. The service account needs access to the files
you share and to the destination of each download.

### Linux with systemd

```sh
sudo nova service install
sudo nova --data-dir /var/lib/tensorworks-nova/profile health
sudo systemctl status tensorworks-nova
sudo journalctl -u tensorworks-nova
```

The installer creates the system account `tensorworks-nova` if absent.
The unit runs a private copy of the CLI under `/usr/local/lib/tensorworks-nova`.
Use `sudo systemctl restart tensorworks-nova` to restart it.

### macOS

Choose an existing non-root account for the launch daemon. Use a dedicated
account if you can. Replace `novauser` with its short name.

```sh
sudo nova service install --user novauser
sudo nova --data-dir /Library/TensorworksNova/profile health
sudo launchctl print system/net.tensorworks.nova.service
```

The launch daemon uses a copy of the CLI in `/Library/TensorworksNova`.
Its error log is `service.log` there. Use
`sudo launchctl kickstart system/net.tensorworks.nova.service` to start
it again after stopping it.

### Windows

Install the MSI first. Open an elevated PowerShell window and run

```powershell
nova service install
nova --data-dir "$env:ProgramData\TensorworksNova\profile" health
Get-Service TensorworksNova
```

Windows runs the installed binary under the virtual account
`NT SERVICE\TensorworksNova`. Use `Restart-Service TensorworksNova` to
restart it.

### Updates and removal

Run `nova service uninstall` with the same administrator privileges before
removing or replacing the CLI. This stops and unregisters the service.
It leaves the account, profile, downloads and key file in place.
Install the updated CLI and repeat the installation command to reuse them.

## Manage a running node

The examples use a shell running as the service account or administrator.
Set `NOVA_DATA_DIR` to the profile path above or use `--data-dir` on each
command. On Linux you can run these commands in a root shell.

```sh
export NOVA_DATA_DIR=/var/lib/tensorworks-nova/profile
nova health
nova --remote peers
nova --remote follow INDEX_ID --trust VERIFIED_PUBLIC_KEY
nova --remote indexes
nova --remote replicate INDEX_ID --budget 5GB
nova --remote replication status
nova --remote bandwidth --upload 5MB
nova --remote download INDEX_ID 1 --paused
nova queue
nova queue resume JOB_ID
nova queue pause JOB_ID
nova queue cancel JOB_ID
nova --remote history
nova --remote unfollow INDEX_ID
```

Verify the publisher's key independently before using `--trust`. For a
private invite use `nova --remote follow -` and enter it at the prompt
or pipe it into stdin. The service never asks for input.

- `--remote` sends a command to the running process through a private Unix
  socket or local Windows named pipe. It opens no management TCP port.
  Protect access to the profile. Anyone who can control the service can
  change network settings and download files as that account.
- `health`, `queue` and `stop` always contact the service. Health returns
  JSON with the PID, peer ID, uptime, peer count, worker status and number
  of replicas with failed work. It exits nonzero if the service cannot be
  reached or a worker reports unhealthy. Zero peers is valid. Check
  `replication status` and `queue` separately for individual failures.
- `--remote download` and `--remote download-torrent` return a numeric job
  ID after saving the job. Use an absolute path for a torrent file or
  supply a magnet link. Magnet metadata must resolve before queueing.
  Downloads default to the profile's `downloads` folder. Pass an absolute
  directory with `-o` to override it. Up to three jobs run at once. Failed
  jobs retry after 30 seconds. Paused jobs stay paused across restarts.
  Cancellation removes the job and keeps completed files.
- Other live commands include `search`, `files`, `settings`, `connection`,
  `private-only`, `compression`, `bridge`, `usenet`, `bittorrent`,
  `torrent-status`, `seeding` and `seeding-limits`. Restart after changing
  network bindings to restore all eligible transports. Commands that
  handle key material, proxy passwords or publishing run offline.
- `nova stop` requests a clean exit. The service also handles Ctrl+C,
  SIGTERM and Windows service stop and shutdown events. It stops taking
  commands, cancels active downloads while retaining their queue records,
  waits for ongoing work and checkpoints seeding counters. An intentional
  stop leaves the service registered for the next boot.

## Run under your own supervisor

Create the credential once, outside a new, empty profile. Keep the directory
private to the service account. On Unix use a file mode of 600 or 400.
On Windows restrict the directory ACL to the service account and trusted
administrators before creating the key.

```sh
umask 077
mkdir -p "$HOME/nova-service"
cd "$HOME/nova-service"
nova init-service-key master.key
nova --data-dir "$PWD/profile" --master-key-file "$PWD/master.key" serve
```

The same flags work for offline commands such as `private-only on` or
`keys import`. For a service installed at boot, `master.key` is beside
the `profile` directory. Stop the daemon before offline maintenance
and run commands as its account to preserve file ownership. Keep the
desktop app on its own profile.

The master key is a random 32-byte file. Nova uses it to encrypt stored
keys and the peer identity without accessing the desktop keychain. Anyone
with both the file and profile can recover those secrets. **Back up the key
separately.** The installer retains an existing key. Supplying a different
one fails before the service can replace its identity. To migrate, import
an encrypted [key backup](settings.md#keys) into a fresh service profile
and follow or publish the desired indexes there. Never use `NOVA_KEYSTORE=0`
to provision a real node.

[All guides](README.md)
