---
title: Check that it works
description: Confirm that nodes reach the controller and each other.
---

On any node:

```sh
sudo i3t status              # controller connected, and the route to every other node
sudo i3t ping <node>         # round trips to another node
ping <virtual-ip>            # through the virtual network adapter
ssh <node>.<network>.i3t     # by name, for example nas.home.i3t
```

## Without sudo

`i3t status`, `i3t routes` and `i3t ping` ask the running node over its local interface. root and the account that runs the node always can; other accounts need an admin to allow them first, which takes effect after the node restarts:

```sh
sudo i3t local allow alice       # or group:staff for the members of a group
sudo systemctl restart i3t       # macOS: sudo launchctl kickstart -k system/com.github.fuqiuluo.ice3tier
i3t status                       # alice, no sudo
```

`sudo i3t local list` shows who is allowed, `sudo i3t local deny alice` takes it back. The list lives in `[local]` of `config.toml` in the state directory. On Windows run `i3t local allow <account>` in an administrator terminal, then `Restart-Service i3t`.

## Names

Names work out of the box on Linux with `systemd-resolved`. Elsewhere, write them into the hosts file, or use the virtual IP:

```sh
sudo i3t hosts --apply
```

## From here on

Everything else is done in the web UI or with `i3tctl`: exits and proxies, port forwards, groups and access rules.

If something is off, see [Troubleshooting](../../reference/troubleshooting/).
