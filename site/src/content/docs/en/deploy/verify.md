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

Every `i3t` command asks the node program over its local interface: looking at the status and pinging, and also joining a network, changing settings and restarting. root and the account that runs the node always can; other accounts need an admin to allow them first, which takes effect at once:

```sh
sudo i3t local allow alice              # look only: status, routes, ping. Or group:staff for the members of a group
sudo i3t local allow alice --operator   # also join and leave networks, change settings, restart the node
i3t status                              # alice, no sudo
```

`sudo i3t local list` shows who is allowed, `sudo i3t local deny alice` takes it back. The list lives in `[local]` of `config.toml` in the state directory. On Windows run `i3t local allow <account>` in an administrator terminal.

The node program (the system service) stays up whether or not the node has joined a network and whether or not its configuration is valid. `i3t status` says what state it is in: not joined yet, stopped with `i3t down`, a broken configuration, or failed to start and retrying. It exits with 0 (the node runs), 3 (the node program is up, the node is not running) or 1 (the node program cannot be reached).

## Names

Names work out of the box on Linux with `systemd-resolved`. Elsewhere, write them into the hosts file, or use the virtual IP:

```sh
sudo i3t hosts --apply
```

## From here on

Everything else is done in the web UI or with `i3tctl`: exits and proxies, port forwards, groups and access rules.

If something is off, see [Troubleshooting](../../reference/troubleshooting/).
