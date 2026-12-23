# In-mesh DNS

With in-mesh DNS you reach nodes by name: `ssh alice.mesh` works where
you would otherwise type `10.21.0.7`. tincd answers these lookups
itself from the addresses each node announces.

Only your own node needs tincr for this. The other nodes, including
ones running the original tinc implementation, work as they are.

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

tincd answers only on `DNSAddress`, so it runs next to
`systemd-resolved` or any other local resolver.

## Which names resolve

| Lookup | Answer |
|---|---|
| `alice.mesh` | Every single address (`/32` or `/128` `Subnet`) of node `alice`. |
| An alias | `Alias = web` in `hosts/alice` makes `web.mesh` resolve to `alice`. An alias may contain dots: `printer.office.mesh`. |
| Reverse lookup of a node address | The node's name, so `who`, `last` and `journalctl` show names. |
| Any other name | "Not found", or the answer of a `DNSForward` resolver. |

Names exist for single addresses only. A wider subnet such as
`10.0.0.0/24` is a route.

## System setup

Configure your resolver to send `mesh` lookups to `DNSAddress` and
keep all other names where they go today. In `tinc-up` the values are
available as `$DNS_ADDR`, `$DNS_ADDR6` and `$DNS_SUFFIX`.

**systemd-resolved**, in `tinc-up`:

```sh
resolvectl dns    "$INTERFACE" "$DNS_ADDR"
resolvectl domain "$INTERFACE" "~$DNS_SUFFIX" "$DNS_SUFFIX"
```

The second line also makes the short form work: `ssh alice`.
systemd-resolved sends reverse lookups to tincd for addresses in the
subnet of the tinc interface. For other mesh ranges add a domain such
as `"~21.10.in-addr.arpa"` to the second line.

**Android:** put both lines into the [invitation](ANDROID.md#use-hostnames).

**NixOS:** the [NixOS module](NIXOS.md) sets this up for you.

**dnsmasq**, with the second line for reverse lookups in
`10.21.0.0/16`:

```
server=/mesh/10.21.0.53
server=/21.10.in-addr.arpa/10.21.0.53
```

**unbound:**

```
forward-zone:
  name: "mesh."
  forward-addr: 10.21.0.53
forward-zone:
  name: "21.10.in-addr.arpa."
  forward-addr: 10.21.0.53
```

**NetworkManager:** set `dns=systemd-resolved` in
`NetworkManager.conf` and use the `resolvectl` lines above.

## Forwarding other names

On a desktop the resolver sends only `mesh` names to tincd and all
other names to your normal DNS server. Android sends every lookup of
the phone to the VPN's DNS server, also the one for `example.com`. On
its own tincd answers those with "not found", and websites stop
loading.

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
  mobile network, or a public one. On Linux, make sure its address is
  routed outside the tinc interface.
- **Changing networks:** a VPN app can replace the resolvers while
  tincd runs, for example when the phone moves from Wi-Fi to mobile
  data.
- **`OnDemand`:** a sleeping node answers lookups while it stays
  asleep. The connection that follows a lookup wakes it.
- **Android Private DNS:** leave it on "Automatic" (the default) or
  "Off". With a provider hostname set, `mesh` names do not resolve.

## Limits

- One `DNSSuffix` per network.
- A node name is a single label. Only an alias may contain dots.
- Forwarding uses UDP and asks the resolver for every lookup. An
  answer too large for UDP fails.
- Answers are unsigned.
