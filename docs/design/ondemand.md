# `OnDemand`: sleeping nodes

A node with `OnDemand = yes`, typically a phone, sleeps while the VPN
is unused. Asleep it keeps a single dormant meta connection, its
doorbell, and one timer that checks it. A peer that stays awake holds
the other end, takes the sleeper's packets and wakes it.

## 1. Sleep and wake

**Going to sleep.** After `IdleTimeout` seconds without traffic the
node asks a `ConnectTo` peer to hold its doorbell and closes every
other meta connection. It leaves the graph, and a sleeper without a
doorbell is unreachable until it wakes itself. All timers stop except the
doorbell check and the systemd watchdog, and resume on wake with their
full interval. The control socket is still served. Incoming meta
connections are refused, because a peer with an outgoing slot to the
sleeper would redial after every sleep and wake it again.

**Waking up.** Two things wake the node: a packet from its own device,
or `WAKE` on the doorbell. The cause is logged.

**Reconnecting.** A node woken over the doorbell answers `AWAKE` and
keeps using that connection. A node without a doorbell dials all
`ConnectTo` peers at once, keeps the first to complete the handshake
and closes the others. The fastest handshake belongs to the closest
peer: the local node on a LAN, the nearest public one on mobile. When
the kept connection fails, all are dialled again. Since only one
connection is kept, all `ConnectTo` peers must belong to the same
connected mesh.

**Data.** Packets travel directly between peers over UDP as usual,
including `LocalDiscovery`. Packets that have no route or tunnel key
yet are held for up to 10 s, so the first ping succeeds. The node logs
when directed unicast has passed both ways after a wake. From then on a
mobile app needs no wake lock: each packet wakes the host.

### Traffic that keeps a node awake

Only directed unicast keeps a node awake or wakes it: packets from the
device and packets that peers deliver to it. The following never
count, because on a real mesh this traffic is steady and would keep
the node up forever:

- multicast and broadcast, including the broadcast address of a known
  subnet and a `BroadcastSubnet`
- IPv6 link-local
- queries to `DNSAddress`
- answers the daemon makes itself: ARP, NDP, ICMP and DNS

### Restrictions

`OnDemand` needs router mode on a TUN device and is refused at startup
together with:

- **`DeviceStandby`:** `tinc-up` would wait for a peer, while waking
  waits for a packet from the interface `tinc-up` configures.
- **A TAP device:** the kernel wants ARP or NDP answered before it
  sends the packet that would wake the node.
- **`UPnP`:** its thread never sleeps.

`Shards` is forced to 1.

## 2. Doorbell

The diagrams are animated and loop. The text adds what they leave out.

| Request | Direction | Meaning |
|---|---|---|
| `DORMANT [SECONDS [SUBNET]...]` | sleeper to relay | Hold this connection as my doorbell, probe it every `SECONDS` (default 540) and stand in for these subnets. |
| `DORMANT 0 SECONDS` | relay to sleeper | Held, with the interval the relay set. |
| `DORMANT 1` | relay to sleeper | Refused. |
| `WAKE` | relay to sleeper | A packet for you is waiting here. |
| `AWAKE` | sleeper to relay | I am awake, this is a normal meta connection again. |

Every router-mode node that forwards packets and runs without
`OnDemand` is a relay. It needs no configuration and announces
itself with an option bit in its `ACK`. Every `DORMANT` gets exactly
one answer.

### Park

![Park](ondemand/1-park.svg)

- A relay holds up to 100 sleepers and refuses a connection it cannot
  probe with TCP keepalive.
- The relay stands in for exactly the subnets the last `DORMANT` lists,
  so a relay that just restarted knows them too. A sleeper whose
  `Subnet` lines change on a reload sends `DORMANT` again.
- With `StrictSubnets` on the relay, only subnets in its own
  `hosts/SLEEPER` count.
- One `DORMANT` lists up to 32 subnets. A sleeper that has more is
  reachable at the first 32 while it sleeps, and logs an error.
- A third node with `StrictSubnets` accepts a stand-in only if its own
  `hosts/RELAY` lists it.
- The relay stands in until the sleeper is reachable in its graph, so
  third nodes have a route at every moment. A doorbell it still holds
  then, on another connection, is closed.

### Wake

![Wake](ondemand/2-wake.svg)

- Only directed unicast is held and rings, as defined in section 1.
- `WAKE` is repeated every 3 s while packets wait, because a TCP ACK
  only shows that the sleeper's kernel received it.

![WAKE cutoff](ondemand/3-wake-cutoff.svg)

- A packet still held after 15 s gets ICMP unreachable.

### Sleeper

![State machine](ondemand/6-state-machine.svg)

- The sleeper asks a peer only after its `ACK` showed the relay bit.
- A race or an unanswered `DORMANT` ends after 10 s. A dial that was
  cut off there goes on with the peer's next address in the next race.
- The sleeper sends `PING` after `AWAKE`: its own traffic may wake it
  onto a doorbell that died unnoticed. A doorbell that does not answer
  within `PingTimeout` is closed, and the sleeper dials like any node.
- A sleeper without a doorbell retries with a backoff that restarts on
  a network change. It stops once every `ConnectTo` peer is known to
  be no relay.
- A relay that closes the connection it is asked on counts as having
  refused until the next retry.

![Network change](ondemand/4-network-change.svg)

- tincd does not detect network changes itself. Mobile apps pass the
  network id at start with `-o NetworkId=ID` and report changes over
  the control socket.
- A search that found nothing returns to the old doorbell and checks
  it at once.

![Keepalive](ondemand/5-keepalive.svg)

- `DoorbellKeepalive` fixes the interval. Unset, the interval adapts
  as shown, with one state per network id, kept on disk.
- The Android app checks at most every 9 min, as Doze allows 7 alarms
  an hour. With a shorter or a fixed interval the relay probes first
  and the sleeper checks after 1.5 intervals.
- The `PONG` has to arrive within `PingTimeout`.
- A check counts towards growing, and a loss towards shrinking, only
  if the doorbell was silent for a whole interval before it.
- Only a reset, a timeout or a missing `PONG` is a loss. A doorbell
  closed by either end says nothing about the interval.
- What a doorbell has shown counts for the network and the interval it
  was asked on. A doorbell that survives a network change is asked
  again at its first check.
- All timers count the time the host was suspended, so an overdue check
  fires on resume. A mobile app with its own alarm can run
  the check over the control socket. Without a doorbell this starts
  the search that is waiting for its retry.
- Without such reports, a node reads a network change as a dead NAT
  mapping and settles on a short interval. It stays reachable and
  pays in energy.

### Limits

- A relay cannot tell a sleeping node from one whose NAT mapping died.
  Such a doorbell attracts traffic until keepalive or the cutoff
  removes it.
- A network with a NAT timeout under 2 min keeps losing its doorbell.
