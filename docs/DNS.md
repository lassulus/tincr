# In-mesh DNS

With in-mesh DNS you reach nodes by name: `ssh alice.mesh` works where
you would otherwise type `10.21.0.7`. tincd answers these lookups
itself from the addresses each node announces.

Only your own node needs tincr for this. The other nodes, including
ones running the original tinc implementation, need no change.

## Enable it

Add to `tinc.conf`:

```
DNSAddress = 10.21.0.53
DNSSuffix  = mesh
```

- `DNSAddress` is the address your system sends lookups to. Pick a free
  address inside the mesh prefix. For IPv6, add a second line such as
  `DNSAddress = fd21::53`.
- `DNSSuffix` is the domain the node names live under.

Then tell your system to use it, as described under
[System setup](#system-setup).

tincd needs no port 53 for this, so it runs next to `systemd-resolved`
or any other local resolver.

## Which names resolve

| Lookup | Answer |
|---|---|
| `alice.mesh` | Every single address (`/32` or `/128` `Subnet`) of node `alice`. |
| An alias | `Alias = web` in `hosts/alice` makes `web.mesh` resolve to `alice`. An alias may contain dots: `printer.office.mesh`. |
| Reverse lookup of a node address | The node's name, so `who`, `last` and `journalctl` show names. |
| Any other name | "Not found", unless `DNSForward` is set. |

A wider subnet such as `10.0.0.0/24` is a route and has no name.

## System setup

tincd does not change `/etc/resolv.conf`. Configure your resolver to
send only `mesh` lookups to `DNSAddress`. In `tinc-up` the values are
available as `$DNS_ADDR`, `$DNS_ADDR6` and `$DNS_SUFFIX`.

**systemd-resolved**, in `tinc-up`:

```sh
resolvectl dns    "$INTERFACE" "$DNS_ADDR"
resolvectl domain "$INTERFACE" "~$DNS_SUFFIX" "$DNS_SUFFIX"
```

The second line also makes the short form work: `ssh alice`.

**NixOS:** the [NixOS module](NIXOS.md) sets this up for you.

**dnsmasq:**

```
server=/mesh/10.21.0.53
```

**unbound:**

```
forward-zone:
  name: "mesh."
  forward-addr: 10.21.0.53
```

**NetworkManager:** set `dns=systemd-resolved`, or use
`ipv4.dns-search` with the domain `~mesh`.

## Forwarding other names

On a desktop the resolver sends only `mesh` names to tincd and all
other names to your normal DNS server. Android cannot split lookups
this way. Once the VPN is up, every lookup of the phone goes to
`DNSAddress`, also the one for `example.com`. tincd would answer "not
found", and the phone could no longer open any website.

`DNSForward` solves this. tincd still answers `mesh` names itself and
passes every other lookup on to the resolver you name:

```
DNSForward = 192.0.2.53
```

Repeat the line for more resolvers. tincd asks all of them and uses
the fastest answer. A resolver on another port is written as
`192.0.2.53:5353` or `[2001:db8::53]:5353`. `tinc reload` applies a
changed list.

- **Pick a resolver outside the VPN.** Use the one of your Wi-Fi or
  mobile network, or a public one. On Linux, check that no route sends
  its address into the tinc interface.
- **Changing networks:** a VPN app can replace the resolvers while
  tincd runs, for example when the phone moves from Wi-Fi to mobile
  data.
- **`OnDemand`:** a lookup does not wake a sleeping node. The
  connection that follows it does.
- **Android Private DNS:** leave it on "Automatic" (the default) or
  "Off". With a provider hostname set, Android bypasses the VPN's DNS
  server and `mesh` names may stop resolving.

## Limits

- One `DNSSuffix` per network.
- A node name is a single label. Only an alias may contain dots.
- Forwarded lookups are not cached and use UDP only, so a very large
  answer that needs TCP fails.
- Answers are not DNSSEC-signed.
