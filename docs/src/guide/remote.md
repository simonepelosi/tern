# Remote Hosts and Phones

Tern can show the sessions of another machine in your window, as if they
ran locally: their shells, agents and files run there. Phones and tablets
work the same way, with your computer as the host.

## Adding a host

**Add remote host…** ⌃⌘N (Ctrl+Shift+Y) sets a machine up over your own
`ssh`, so your `~/.ssh/config`, keys and jump hosts apply. It logs in,
installs Tern there if needed (in your home folder, never with `sudo`),
starts Tern's remote service as your user, adds this device's key to the
host's `authorized_keys` and pins the host's key. The same from a shell:

```sh
tern remote setup [user@]HOST[:SSH-PORT]
```

Tern then connects over UDP port 8376, or through Stencil's relay when that
port can't be reached ([you can turn the relay off](#using-tern-without-the-relay)).

When a Linux systemd user service runs with `--authorized-keys`, setup adds
the key there instead of to `~/.ssh/authorized_keys`. If that file isn't
writable, setup prints the path and the line to add.

On macOS, nobody needs to sign in at the desktop, and closing SSH or signing
out of the desktop doesn't stop the service. Run **Add remote host…** again
to move an older installation out of the desktop session; its host key stays
the same. By default, a desktop sign-in or another SSH setup starts the
per-user service after a reboot. For unattended startup, opt in below.

## Working with hosts

| Command | Does |
| --- | --- |
| **Switch host…** ⌃⌘H (Ctrl+Shift+J) | Show another host's sessions, or connect to a saved host |
| **Switch host window…** | Show another of the current host's windows here: the sessions its window there runs, or those a window left running |
| **New session on host…** | Start a session there |
| **Disconnect from host…** | Close the connection; the host stays saved and its programs keep running |
| **Forget saved host…** | Remove a host from the list |
| **Update remote host…** | Update a host running an older Tern (also **Update** on its row in Settings › Hosts, or `tern remote update HOST`): it installs the newest build there, no sign-in needed, and your sessions there carry on |

Connecting opens a session of your own on the host when it kept none for
this window. If the host's other windows run sessions, **Add remote host…**
then offers them: pick one to attach to it instead (the window remembers
the choice), or press Esc to keep the new session. From a shell:

```sh
tern remote windows HOST          # the host's windows and what they run
tern remote attach HOST [WINDOW]  # show one of them in Tern
```

`tern remote attach` picks the window running sessions when there's only
one and asks which otherwise; `1` names the host's first window.

Two windows showing the same sessions share them. Closing one for good,
while its Tern keeps other windows open, leaves the programs running if
someone picked or looked at the sessions in the other window, and the close
question names who. A window that only reconnected by itself doesn't keep
them running. A phone doesn't either: the question says when one has the
sessions on screen.

The Files pane works on the host's files; **Files: Upload files to remote
folder…** and **Files: Download to this machine** copy between machines.
In a shell on the host, `tern download PATH` and `tern upload` do the same.

Settings › Hosts lists the hosts you use, the ones in your SSH config, and
the host keys Tern has pinned. **Connection notices** says when a host
can't be reached or drops. **Remote panes reach localhost on** picks whose
`localhost` a remote pane's browser blocks open: the remote host's (the
default) or this machine's.

While Settings › Sessions › At launch › **Reconnect to remote hosts** is on
(the default), Tern reconnects to your saved hosts when it starts, including
hosts you disconnected from: to stop one from coming back, forget it. With
the setting off, saved hosts wait in Settings › Hosts until you connect to
them.

### Opening a remote dev server in your own browser

Right-click an `http://localhost`, `127.0.0.1` or `[::1]` link in a remote
pane and pick **Forward port and open in default browser**. Tern forwards
that port from the pane's host to your computer, on the same port number
when it is free and on another one otherwise, and opens the page there.
Picking the same port again reuses the forward, which lasts until you stop
it or disconnect the host.

Settings › Hosts › Port forwarding lists the forwarded ports. Each can be
opened in the default browser again or stopped, which also closes the
connections open through it.

To have a click do the same, turn on **Forward localhost links from
remote panes** there. Then ⌥-click (Alt-click) opens such a link in
a browser block instead. Tern forwards a port only when you open a link to it,
never because a server started.

Only your computer can reach the forwarded port, and only the browser Tern
opened gets through: another browser, or `curl`, gets `403 Forbidden`. After
restarting the browser, open the link from Tern again. `https://` links
can't be forwarded, and the item is missing when the host's access policy
forwards nothing for your login.

## Starting an unattended Mac at boot

To host **your own account** after a reboot *before any login*, run this on
the Mac as yourself. Don't use `sudo`:

```sh
tern remote install --user --at-boot
```

It starts the same service now and adds an `@reboot` entry to your own
crontab. Your host key and authorized clients stay the same. To stop
starting it at boot, remove the Tern `@reboot` line with `crontab -e`.
If this Mac doesn't allow your account to use cron, Tern reports the
failure; the service still runs until reboot. No service can start while
FileVault is waiting for the startup disk to be unlocked.

### Serving several accounts

Only the **system service** needs administrator installation: it logs clients
in as different local users. To use it instead of the per-user host:

```sh
sudo tern remote install --allow "$(id -un)"
sudo launchctl bootstrap system /Library/LaunchDaemons/so.stencil.tern.remote.plist
```

Both services listen on the same port. If you're switching from the per-user
service, first move `so.stencil.tern.remote.plist` and, if present,
`so.stencil.tern.remote-login.plist` out of `~/Library/LaunchAgents/`. Stop
the loaded job with `launchctl bootout user/$(id -u)/so.stencil.tern.remote`
(use `gui` instead of `user` for an older desktop-only install).

The system service has its own access policy and host key. Verify its new
fingerprint against `sudo tern remote host-key` when reconnecting.

## Serving this machine

Turn on **Settings › Hosts › Sharing › Share sessions** to offer this
computer's sessions to your other devices, on macOS, Linux and Windows
alike. To pair a phone, choose **Connect from mobile…** here and scan the
code with Tern on Android or iOS. Another computer connects with **Add
remote host…** ([Adding a host](#adding-a-host)), which needs an SSH server
on this computer (on Windows, the OpenSSH Server optional feature).

From a shell:

- `tern remote install --user` sets up your own remote service and prints
  the host key fingerprint clients are asked to trust.
- `sudo tern remote install` (macOS and Linux) sets up the system service,
  which lets several users log in. It runs Tern as root, so it runs only a
  copy root alone can change: installed from a Tern you could change (in
  `~/.local/bin`, or an app bundle you own), it copies Tern to
  `/usr/local/lib/tern-remote` (Linux) or `/Library/Application Support/Tern`
  (macOS) and runs that copy, which updates itself. Run it again to move an
  older system service onto the copy.
- `tern remote serve --user` runs the service in the foreground. To find
  its outside address, the service asks [STUN servers](#direct-connections)
  about every five minutes, keeps the mapping open with up to two that
  answered in between, and asks the router to forward its port (NAT-PMP,
  PCP, UPnP). `--no-stun` and `--no-portmap` turn those off, for a host that
  clients reach on its LAN or VPN address or through the relay.
- `tern remote host-key --user` prints the host key again.
- `tern remote pair [--addr IP:PORT]...` prints a code that pairs a phone with
  this computer, as **Connect from mobile…** shows it, for a computer without a
  window. Pass `--addr IP:PORT` (up to four times) to advertise explicit direct
  addresses in order instead of the ones Tern finds; the relay stays the
  fallback unless it is [turned off](#using-tern-without-the-relay).
- `tern remote trust HOST[:PORT] SHA256:…`, on the connecting device, pins
  a host's key as `host-key` printed it.
- `tern remote hosts`, `tern remote discover` and `tern remote forget
  ADDRESS` list saved hosts, find hosts nearby and forget one.

### Keeping the host awake

On a macOS, Linux, or Windows host, add this to the host account's
`settings.json` to prevent automatic system sleep during remote use.
The setting is off by default.

```json
{
  "remote_sleep": {
    "enabled": true,
    "idle_minutes": 45
  }
}
```

A new remote connection starts active. Input in a terminal, a plugin's
block or a shared screen and edits to an open file renew that connection's
45-minute window (or the configured number of minutes, at least one).
Edits to canvases, notebooks and databases do not.
Output and keepalives do not renew it. When no active connection remains,
Tern lets the host sleep again without disconnecting idle clients. Input
can renew the request as long as the host is awake.

The request does not keep the display on or prevent locking or shutdown.
Linux uses GNOME's suspend inhibitor when available and falls back to
systemd-logind's sleep inhibitor, which can also block manual suspend.
OS power policy can override a request, and Tern continues serving if it
cannot get one.

### Host keys and endpoint ids

A host proves itself with a post-quantum host key: Ed448 and ML-DSA-44
signatures together. Its **endpoint id** names that key, so a device that
connects by endpoint id (`user@<endpoint id>`, through the relay) needs no
trust prompt. `tern remote host-key` prints it as 66 hex digits starting
with `01`; the same id also reads as 53 lowercase letters and digits, the
form pairing codes carry:

```json
{"endpoint_id":"01…","fingerprint":"SHA256:…"}
```

A host set up with a Tern from before post-quantum keys makes its new key
the next time its service starts, and keeps its old Ed25519 key beside it.
Until January 7, 2027 the old key vouches for the new one: a device that
pinned the old key connects as before, then moves the host to the new key
on its own (its pin, its saved hosts, its endpoint id) without asking. While
the host still has its old key, `tern remote host-key` also prints it as
`legacy_endpoint_id` and `legacy_fingerprint`. From January 7, 2027 old
keys are refused: a device that has not connected since must connect by the
new endpoint id, or pin the new fingerprint with `tern remote trust`.

Connections also agree on their keys with a post-quantum exchange
(X25519MLKEM768), so traffic recorded today stays unreadable to a later
quantum computer. This needs a Tern that has it on both ends; with an older
one they use X25519. `tern remote doctor` names the exchange a host agreed
on.

## Phones and tablets

Tern for iPhone, iPad and Android drives your computer's sessions. On the
computer, **Connect from mobile…** shows a pairing code to scan with the
app; `tern remote pair` prints one in a terminal. See
[Tern on iPhone, iPad and Android](../guides/mobile.md) for getting
the app, pairing, removing a phone and adding hosts by address.

To set a [session start folder](tabs-panes-sessions.md#session-start-folder)
on a phone, tap **…** beside the session in the drawer, choose **Set session
start folder…**, then type a path or pick a suggestion and tap **Done**.
On a wide tablet, use the folder icon in **Switch session…** and press Return.
Suggestions come from the remote computer.

A paired computer reaches the phone while the app is closed: an agent that
starts waiting for you sends a notification, and while agents work a Live
Activity (iOS) or an ongoing notification (Android) shows what they do.
Settings › Agents › Notifications › Live Activity turns that off.

## Direct connections

A connection made through the relay moves to a direct one when both sides can
reach each other. To offer an address that works from outside your network,
Tern asks public STUN servers what address it is seen at: those of
Cloudflare, Google, Twilio and Nextcloud and, only on a computer set to a time
zone of mainland China, Xiaomi's and Bilibili's when fewer than two of the
others answer. They see your IP address, never what you connect to.

Settings › Hosts › Direct connections › **Built-in STUN servers**, turned
off, asks your own servers instead: `stun_servers` in `settings.json`, such as
`["stun.example.com", "192.0.2.1:3479"]` (port 3478 unless given). Name two or
more, since telling how your router maps ports takes two answers. An empty
list asks none, and more connections stay on the relay. With the relay turned
off no STUN server is asked, whatever `stun_servers` says. `tern remote serve
--user` follows the setting from its next start; for the system service, use
`--no-stun`.

## Using Tern without the relay

Turn off **Settings › Hosts › Sharing › Use Stencil's relay** to keep your
connections on your own networks. It is each machine's own choice, set on that
machine: a computer's covers both the sessions it serves and the hosts it
connects to. With it off, that machine's Tern never contacts the relay or the
public STUN servers, and never asks the router to forward a port. On a computer
without a window, put `"relay": false` in `settings.json`; the running service
follows at once. Phones have no switch.

Devices then connect over a network they are both on: your LAN, or a VPN such
as Tailscale, WireGuard, ZeroTier or Cloudflare Mesh. A pairing code offers
the computer's addresses on these, so give the computer an address that does
not change (a DHCP reservation on your router, or its VPN address): a paired
phone finds it there. `tern remote pair --addr IP:PORT` offers an address Tern
does not find itself.

After turning it off, scan a new code (**Connect from mobile…**) on each phone
already paired, unless the phone already connects over Tailscale, Mesh or
directly: older codes do not carry LAN or VPN addresses.

- A paired phone is not told of the setting: it may still try the relay, where
  it no longer finds the computer.
- Notifications to a phone whose app is closed use Tern's push service, not
  the relay, so this switch does not stop them. See
  [Notifications and the Live Activity](../guides/mobile.md#notifications-and-the-live-activity).
- Send to cloud reaches its machines through the relay, so it is unavailable
  while the relay is off.
- A service of your own that you gave a `--relay URL` refuses to run while the
  switch is off, so this computer can no longer be reached: take `--relay` out
  of its command first.
- A `settings.json` that cannot be read (a typo in it, say) also counts as off,
  until it can be read again.
- The system service (`sudo tern remote install`) does not read the setting.
  Add `--relay none --no-stun --no-portmap` to its `tern remote serve` command,
  then apply the edit. On Linux, edit
  `/etc/systemd/system/tern-remote.service` and run:

  ```sh
  sudo systemctl daemon-reload && sudo systemctl restart tern-remote.service
  ```

  On macOS, add each word as a `<string>` under `ProgramArguments` in
  `/Library/LaunchDaemons/so.stencil.tern.remote.plist`, then reload it
  (`kickstart` does not reread the file):

  ```sh
  sudo launchctl bootout system/so.stencil.tern.remote
  sudo launchctl bootstrap system /Library/LaunchDaemons/so.stencil.tern.remote.plist
  ```

## When a host doesn't connect

```sh
tern remote doctor [user@]HOST
```

tests each step between this machine and the host on its own (the address,
your keys, UDP to the port, the relay, the pinned host key and logging in)
and prints `ok`, `warn`, `FAIL` with the fix, or `skip` for each. On the
host, `tern remote doctor --host` checks the service's side.
For a user service, run `tern remote doctor --host --mode user` as the user
running it. On Linux, it checks the running systemd user service's key file
and access policy, and `journalctl --user -u tern-remote` shows its log.
For a system service, use `sudo tern remote doctor --host --mode system`.
