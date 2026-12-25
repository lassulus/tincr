# Android

To add a phone to your network, run `tinc invite` on one of your nodes and
scan the QR code with the [app](../README.md#android). A small script on
that node decides which address the phone gets.

The examples continue the [quickstart](QUICKSTART.md): the network is
called `myvpn` and uses `10.20.0.0/24`.

## Choose an address

Create `/etc/tinc/myvpn/invitation-created` on the node that invites the
phone:

```sh
#!/bin/sh
case $NODE in
  phone) ip=10.20.0.7 ;;
  *) exit 0 ;;
esac
cat >> "$INVITATION_FILE" <<EOF
Ifconfig = $ip/24
Subnet = $ip/32
EOF
```

Then make it executable:

```sh
chmod +x /etc/tinc/myvpn/invitation-created
```

`tinc invite` runs the script each time and sends the added lines to the
phone. To add a second phone, give it its own line under `case`.

- `Ifconfig` sets the phone's address. With `/24`, the phone reaches all of
  `10.20.0.0/24` through the VPN.
- `Subnet` tells the other nodes that this address belongs to the phone.
- `Route = 192.168.5.0/24` is optional. Use it to reach a network behind
  one of your nodes. That node needs the same range as its `Subnet`.

## Invite the phone

```sh
tinc -n myvpn invite phone
```

Scan the QR code with the app, or open the `tinc://join/` link on the
phone. If you see neither, the command tells you what is missing.

The phone connects to the node that invited it, so tincd must be running
there and [its port must be open](FIREWALL.md).

An invitation works once and expires after a week. Keep it private: whoever
uses it first joins your network.

## Use hostnames

To open `alice.mesh` on the phone, add two lines below `Subnet` in
`invitation-created`:

```
DNSAddress = 10.20.0.53
DNSSuffix = mesh
```

- `DNSAddress` is any free address in your network, IPv4 or IPv6. The phone
  needs an address of the same kind.
- `DNSSuffix` is the domain of the hostnames. Use a domain of your own, or one
  that is unused on the internet. `com` would block all `.com` websites.

The short form `alice` works too, see [which names resolve](DNS.md#which-names-resolve).
All other lookups still go to the DNS server of the Wi-Fi or mobile network.

For a phone that has already joined, [invite it again](#replace-a-phone).

If `alice.mesh` does not open:

- Set **Private DNS** in the Android settings to "Automatic" or "Off", then
  turn the VPN off and on.
- On a Wi-Fi without IPv6, Chrome does not find nodes that have only an
  IPv6 address. Give them an IPv4 address too.

## Save battery

To let the phone sleep while the VPN is unused, add two lines below `Subnet`
in `invitation-created`:

```
OnDemand = yes
AutoConnect = no
```

The phone stays reachable: the first packet from either side wakes it. This
needs a tincr node, not a C tinc one, as the inviter. See `OnDemand` in
tinc.conf(5).

A phone that has already joined needs [a new invitation](#replace-a-phone).

**Settings → Statistics** shows how long tincr was awake and why. While the VPN
is on, adb prints the records, and with `log` added tincd's log:

```sh
adb shell dumpsys activity service io.github.tincr/.TincrVpnService
```

## Replace a phone

A new phone can take over the name and address of the old one. Do the same
after reinstalling the app, which deletes the phone's key.

```sh
tinc -n myvpn invite --replace phone
```

Once the new phone has joined, this node refuses the old one.

## Import a config file

A device that should keep its key, because it moves here from another app for
example, can import its config directory as a zip instead of joining. In the
app, open **I got an invitation link** or **Settings → Join another network**,
then **Import a config file**.

The zip holds these files, directly or in one folder. All others are ignored.

```
tinc.conf
ed25519_key.priv
hosts/...
vpn.conf
```

`tinc.conf` needs `Name` and `ConnectTo`. `OnDemand = yes` lets the phone
[sleep](#save-battery). `Proxy` and the device, DNS and key file settings
are dropped. `vpn.conf` is read by the app:

```
address 10.20.0.7/24
route 192.168.5.0/24
dns 10.20.0.53
domain mesh
```

- `address` is the phone's own, and is required. IPv4 and IPv6 can both be set.
- `route`, `dns` and `domain` are optional and work like `Route`, `DNSAddress`
  and `DNSSuffix` in an invitation. Hostnames need both `dns` and `domain`.
- `suffix mesh` instead of `domain mesh` resolves `alice.mesh`, but not the
  short form `alice`.
- `bundle https://...` is a gzipped tar of all host files. The app keeps
  `hosts/` equal to it, except for the phone's own file.

The zip contains the private key. Delete it after the import, and do not use
the key on two devices at once.
