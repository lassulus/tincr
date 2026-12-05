# Waking a sleeping `OnDemand` node from outside (phase 2)

Implemented; §8 lists where the code differs from this design and why.

Phase 1 (`OnDemand = yes`, `IdleTimeout`) makes an idle phone cost nothing:
no meta connection, no timers, `epoll_wait` without timeout. The price is
that traffic *towards* the phone fails while it sleeps: the phone is
unreachable in the graph, so every other node answers packets for its
subnets with ICMP net-unreachable locally. A peer dialling the phone's
listening port is refused while it sleeps; otherwise a peer with an
outgoing slot to the phone would redial the moment the phone closes it
and wake it right after every sleep.

Phase 2 keeps one cheap connection open while the phone sleeps: a
*doorbell* to a nearby relay that says "someone wants you". There is no
relay setting. The relay is whichever `ConnectTo` candidate the phone is
already using, if it announces support (§1). It moves when the network
changes. Any tincr node can serve as a relay by default (§2).

## 0. Traffic paths (unchanged from phase 1)

- **Meta connection when awake:** on wake the phone dials *all* its
  `ConnectTo` candidates at once and keeps the first that completes the
  handshake (`ondemand_race_won`); the rest are dropped. Handshake RTT is
  the proximity measure. At home the LAN home server (~1 ms) beats a
  public node (tens of ms). On mobile the nearest public node wins.
  Candidates are exactly the `ConnectTo` lines.
- **Data:** whatever tinc already does: per-peer SPTPS over direct UDP,
  including `LocalDiscovery` to LAN addresses. Data goes over the meta
  path only until UDP is confirmed. Tests:
  `netns::ondemand::ondemand_wake_prefers_near_peer` and
  `netns::ondemand::ondemand_data_goes_direct`.
- **Doorbell:** a dormant meta connection that only rings. It carries no
  data, no gossip and no `PING` other than the keepalive (§4).

## 1. Choosing the relay dynamically

- **Capability flag.** A node that can hold dormant connections sets a
  new bit in the `options` field of `ACK`, next to `INDIRECT`, `TCPONLY`,
  `PMTU_DISCOVERY` and `CLAMP_MSS`. Edge options travel in `ADD_EDGE`, so
  every node sees which peers announce the bit without dialing them. C
  tinc and older tincr nodes do not set it, so they are skipped. C tinc
  preserves and ignores unknown bits, so mixed meshes keep working.
  Pick a bit upstream does not use, below the top byte (which carries
  `PROT_MINOR`), and record it in `docs/COMPAT.md`. Upstream could later
  assign the same bit. That is the one compatibility risk.
- **Going to sleep.** When `IdleTimeout` expires, the phone does not close
  its meta connection if the peer announced the flag. It sends `DORMANT`
  on it instead. The race already chose that peer as the closest, so the
  doorbell lands on the LAN home server at home and on a nearby public
  node on mobile. If the current peer lacks the flag, the phone dials the
  capable `ConnectTo` candidates (the same race, capable ones only), and
  the winner gets `DORMANT`. If no candidate is capable, the phone sleeps
  without a doorbell, as in phase 1.
- **Network change.** Android reports it through `ConnectivityManager`.
  The app already forwards it to tincd as `REQ_RETRY`. In phase 1 that is
  a no-op while asleep. In phase 2, a dormant phone re-races its capable
  candidates on `REQ_RETRY`, sends `DORMANT` to the winner and closes the
  old doorbell. This happens without leaving the dormant state: no edges
  and no graph dump.
- **Waking.** The relay sends `WAKE`. The phone answers `AWAKE` on the
  same connection, which turns it back into a normal meta connection: the
  relay adds the edge and sends the usual state dump. The doorbell peer
  is the current race winner by construction (re-raced on every network
  change), so no new race is needed and wake costs no handshake. If the
  doorbell is gone (§3), wake falls back to the phase 1 race.

## 2. Accepting doorbells

- **Accept by default.** Any node authenticated over the normal meta
  handshake, with its key from `hosts/`, may send `DORMANT`. There is no
  allow-list. Authentication is the same as for any meta connection.
- **Limit.** Each relay holds at most a built-in number of dormant
  connections (order of 100; each costs one socket, SPTPS state and a
  bounded hold queue). A configuration knob is added only if a real
  deployment needs one. When the limit is hit, the relay answers `DORMANT`
  with a refusal, and the phone closes the connection (§8). The phone
  tries the next capable candidate. If all refuse, it sleeps without a
  doorbell and tries again on the next network change or keepalive.
- **Relay behaviour for a dormant connection:**
  - no edge;
  - no gossip forwarded to it;
  - no `PING` from the relay;
  - liveness window ≈ 2× the maximum keepalive interval (§4) instead of
    `PingTimeout`.

## 3. Routing while asleep

- **Fallback subnets.** On `DORMANT` the phone's edges go away, as in
  phase 1. The relay then announces the phone's subnets (the ones the
  graph attributed to the phone) as its own with a high weight, the same
  mechanism as `Subnet = ADDR#WEIGHT`.
  - Other nodes keep a route for those subnets and send packets to the
    relay over their normal tunnel with it. The relay decrypts them and
    sees the destination.
  - The phone is not simply kept in the graph with an edge to the relay,
    because senders would then encrypt end to end to the phone. A
    forwarding relay cannot see the inner destination, and the phone is
    not there to answer the key exchange.
  - On `AWAKE` the phone's own, lower-weight subnets come back and the
    relay withdraws its fallback subnets.
  - When the doorbell moves, the old relay withdraws and the new one
    announces. Briefly overlapping announcements are harmless, because
    the lower weight wins.
- **Wake rule (same as phase 1's idle rule).** Only directed unicast to
  one of the sleeper's subnets rings. Multicast and broadcast never ring
  and never reach this check, because they take tinc's broadcast path.
  That covers `224.0.0.0/4`, `255.255.255.255`, a known subnet's
  broadcast address, `ff00::/8` and IPv6 link-local. On a real mesh the
  steady unsolicited traffic is exactly that kind (discovery beacons,
  SSDP, IGMP, MLD). Ringing on it would wake the phone every 30 s.
- **Hold, then forward.** The first directed-unicast packet makes the
  relay send `WAKE` (debounced). The relay holds that packet and the ones
  after it, bounded per sleeper by count, bytes and ~10 s, like phase 1's
  hold queue. After `AWAKE` it forwards them along the now-best route.
  - Why hold and not drop: the first packet is usually a TCP SYN or a DNS
    query, and losing it costs the sender a 1 s retransmit timeout, often
    more. With holding, the first ping succeeds.
  - On overflow or timeout the relay drops the packet and answers ICMP
    unreachable, as phase 1 does. Packets for those subnets that are not
    directed unicast are dropped without ringing.
- **`StrictSubnets`.** Nodes with `StrictSubnets` reject subnets that are
  not in their own `hosts/RELAY`. With a dynamic relay, listing them
  would mean per-phone entries on every possible relay, so those nodes
  simply cannot wake the phone. They see it unreachable, as today, and
  nothing else breaks. A dormant node cannot make the relay claim foreign
  subnets: the relay re-announces only subnets that the graph already
  attributed to that authenticated node, or that the relay's own
  `hosts/` file grants it (§8).

## 4. Failure cases and keepalive

- **The LAN relay is lost when the phone leaves home.** Android reports
  the network change, and `REQ_RETRY` re-races over mobile (§1). Until
  then the old doorbell is dead, and wake-ups in that window are missed.
  The window is as short as Android's network callback.
- **The relay restarts or the connection dies.** The phone sees EOF, or
  the next keepalive fails. It re-races its capable candidates with
  tinc's existing outgoing-connection backoff. If the relay host vanished
  without a FIN, detection waits for the next keepalive.
- **Keepalive interval vs NAT and carrier timeouts.** The doorbell is a
  phone → relay TCP connection, and both ends must survive the carrier's
  NAT or firewall idle timeout:
  - RFC 5382 asks NATs to keep established TCP mappings for at least
    2 h 4 min, but carrier-grade NATs often expire them after minutes.
    Reported values vary per carrier and APN, from a few minutes to
    hours; they have not been measured for the user's carriers, so
    measure before picking defaults. Home Wi-Fi routers are usually much
    more generous, and a LAN relay sees no NAT at all.
  - In Doze, alarms are deferred except `setAndAllowWhileIdle` and
    `setExactAndAllowWhileIdle`, which fire at most once per nine minutes
    per app. Kernel TCP keepalive timers do not wake a suspended phone.
    The keepalive is therefore driven by such an alarm: the app asks
    tincd over the control socket to send one `PING` on the doorbell.
  - The interval is chosen and adapted in the app, starting from a
    generic 25 min with no network-specific value. If the doorbell dies
    before the next alarm, halve the interval for that network, keyed by
    Wi-Fi SSID or carrier, with a floor of 9 min. After a few successful
    rounds, probe longer again. The relay's liveness window (§2) covers
    the maximum interval.
- **Android constraints.** The VPN app already runs a foreground service.
  Foreground-service processes keep network access in Doze [INFERENCE:
  verify on the Pixel with `adb shell dumpsys deviceidle force-idle`];
  otherwise the user exempts the app from battery optimisation. A socket
  blocked in `read()` costs no CPU. An incoming segment wakes the
  application processor through the modem, which is how FCM delivers
  pushes. After a wake, the app holds a partial wake lock for the few
  seconds until tincd reports a meta peer. tincd runs under the app's
  UID, so it gets the same network policy as the app.

## 5. Battery estimate (estimate, not measured)

Order of magnitude, cellular, screen off:

- One keepalive exchange promotes the radio and holds it for the
  inactivity tail. Literature values for LTE are ~1 W for ~10 s, i.e.
  ~5–12 J per isolated exchange. 5G NR with C-DRX is somewhat lower.
- At one exchange per 25 min (~58/day ≈ 0.3–0.7 kJ/day) against a Pixel
  9a battery of ~5100 mAh × 3.85 V ≈ 70 kJ, the cost is **≈0.5–1 % per
  day**. At the 9-minute floor it is ≈1.5–3 % per day. At home with a
  LAN relay, the keepalive costs Wi-Fi power only.
- For comparison, the always-connected setup sends a TCP `PING` at least
  every 60 s, plus a UDP keepalive every 10 s per active tunnel, plus
  mesh gossip. The radio never reaches idle, which costs tens of percent
  per day and matches the reported drain.
- Waking for real traffic needs no handshake (`AWAKE` on the doorbell).
  It costs one state dump from the relay (tens of KB on a large mesh),
  then `IdleTimeout` of normal operation. A network change costs one race
  over the capable candidates, so keep the `ConnectTo` list short.

## 6. Alternative: UnifiedPush/ntfy as the doorbell

A push service (UnifiedPush with an ntfy server, or FCM) could ring
instead. The relay would POST to the phone's push endpoint, and Android
would deliver the push over its existing push connection with no
keepalive of our own. It is not the default because:

- it adds a service outside the mesh, with its own credentials;
- the phone has to publish its endpoint to whoever may ring;
- with FCM, it depends on Google, which GrapheneOS users often avoid.

The in-mesh doorbell reuses tinc's keys, NAT traversal and graph. It may
be added later as a second ring path on the relay.

## 7. Work items (for when this gets built)

1. **Protocol.**
   - Capability bit in `ACK` options.
   - `DORMANT` (with the refusal answer), `WAKE` and `AWAKE`.
   - Document them in `docs/PROTOCOL.md` and correct its "no capability
     bits" sentence. Record the bit in `docs/COMPAT.md`.
2. **Relay (every tincr node, on by default).**
   - Announce the bit; dormant-connection limit and refusal.
   - Per-connection dormant flag with no edge, gossip or `PING`, and the
     long liveness window.
   - Fallback subnets announced on `DORMANT`, withdrawn on `AWAKE` or
     close.
   - The directed-unicast ring check, debounced `WAKE`, and a per-sleeper
     bounded hold queue that is flushed after `AWAKE`.
3. **Phone daemon.**
   - On idle: `DORMANT` on the current peer if it is capable, otherwise
     race the capable candidates.
   - `REQ_RETRY` while dormant re-races the capable candidates and moves
     the doorbell.
   - `WAKE` → `AWAKE` on the same connection; a lost doorbell triggers a
     re-race with backoff.
   - Control request "send keepalive now".
4. **App.** `setExactAndAllowWhileIdle` keepalive alarm with an adaptive
   interval, and a short wake lock after a wake. The existing network
   callback already sends `REQ_RETRY`.
5. **Tests (netns).**
   - A third node pings the sleeping phone, and the first ping succeeds
     through the hold queue.
   - With a near and a far capable candidate, the doorbell sits on the
     near one. After a simulated network change that makes the far one
     win, the doorbell moves and the near relay withdraws its fallback
     subnets.
   - A C tinc or old-tincr candidate (no bit) is never used as a
     doorbell.
   - A relay at its limit refuses, and the phone parks on the next
     candidate.
   - Multicast or broadcast (SSDP, IGMP, MLD, discovery beacons) to the
     sleeper's network produces no `WAKE`.
   - Gossip churn on the relay produces only keepalive traffic on the
     dormant connection.

## 8. As built

Code: `crates/tincd/src/daemon/ondemand.rs` (sleeper),
`crates/tincd/src/daemon/dormant.rs` (relay),
`android-ondemand/.../Keepalive.kt` (app). Tests:
`crates/tincd/tests/netns/doorbell.rs`. Where it differs from the above:

- **The bit sticks only if both ends set it.** C tinc and tincr OR the
  peer's `ACK` options into their own connection, and so into the edge
  they gossip. An edge with the bit therefore does not say which end
  announced it. A capable node keeps the bit on its connection only if
  the peer set it too. A sleeper takes a node as capable if an edge pair
  carries the bit in both directions (two capable ends), or if that
  node's last `ACK` to the sleeper said so; the latter wins. A
  `ConnectTo` peer it knows nothing about yet (no `ACK`, no edges: right
  after start) is dialled, and its `ACK` decides. Bit `0x00800000`,
  recorded in `docs/COMPAT.md`.
- **Doorbell from the start.** A freshly started sleeper races for a
  doorbell at once, without waking, so it is reachable from outside
  before its first own packet.
- **Who announces it.** Every tincr node in router mode except
  `OnDemand` nodes, which close their connections when they sleep.
- **Request numbers 66–68**, leaving room above C's `LAST = 24`, like
  the punch sub-types (64, 65).
- **A fresh doorbell never becomes active.** Asleep, the phone holds
  back its `ACK` on a dialled connection until the peer's `ACK` arrives.
  The first capable peer to answer wins the race and gets `DORMANT`
  followed by the phone's `ACK`. The relay accepts `DORMANT` in place of
  the next request before `ACK`, so it adds no edge and sends no state
  dump. Losers, and peers whose `ACK` lacks the bit, are closed before
  they see the phone's `ACK`.
- **The relay answers every `DORMANT`**: `DORMANT 0` (held) or
  `DORMANT 1` (refused). It does not close on refusal: a line queued
  right before a close may never leave. The phone closes instead, and a
  refused pre-`ACK` connection that stays open hits the relay's
  authentication timeout.
- **Limits.** 100 held doorbells per relay (debug builds read
  `TINCD_MAX_DORMANT` so the netns test can fill one); per sleeper at
  most 64 held packets, 128 KiB and 10 s; `WAKE` is repeated for new
  traffic after 3 s without `AWAKE`; a held doorbell without a `PING`
  for 2 h is closed.
- **Which subnets.** The relay stands in for the subnets the graph
  attributes to the sleeper plus the `Subnet` lines of its own
  `hosts/SLEEPER` (operator configuration, trusted like with
  `StrictSubnets`): a sleeper that was never active since the mesh came
  up has gossiped nothing. Never what the sleeper itself claims. A relay
  that learns a held sleeper's subnet only after the doorbell arrived (it
  was restarted) stands in for it then. A `DEL_SUBNET` for the sleeper
  withdraws the stand-in.
- **Network change.** `REQ_RETRY` while asleep drops dials begun on the
  old network, redials every capable `ConnectTo` peer including the
  current relay, and the winner replaces the old doorbell (a relay
  holding two doorbells of one sleeper keeps the newer).
- **Keepalive.** `REQ_KEEPALIVE` (control request 18) sends one `PING`
  on the doorbell and closes it if no `PONG` comes within
  `PingTimeout`; without a doorbell it starts a race. It answers `1` if
  a doorbell was lost since the previous call. The app runs it from a
  `setAndAllowWhileIdle` alarm (no exact-alarm permission needed). The
  interval starts at 25 min, halves on a loss (floor 9), and grows by a
  quarter after three good rounds (ceiling 50, inside the relay's 2 h).
  It is kept per transport and, on cellular, per carrier: the Wi-Fi SSID
  needs the location permission. tincd itself arms no keepalive timer,
  so a sleeper without the app (e.g. a laptop) relies on TCP closing and
  on the relay's 2 h window.
- **Wake lock.** The app holds a partial wake lock for 10 s whenever
  tincd logs "Waking up", rather than until it reports a meta peer.
- **Status.** A doorbell shows as bit 20 in `dump connections`; the app
  counts a daemon with only a doorbell as sleeping.
- **Incoming connections are still refused while asleep.** The doorbell
  is dialled by the phone or parked on the connection it already has
  (which may be one the peer dialled while the phone was awake), so the
  refusal does not touch it.
- **Not tested:** the near/far doorbell move (a single relay is redialled
  instead) and gossip churn on the relay.
