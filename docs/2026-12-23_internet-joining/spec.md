# Spec: Joining over the open internet

> **Approved; both phases implemented.** The reconnecting design was simplified during implementation: a lost call keeps its connection and waits, instead of starting numbered attempts.

## Context

A call only connects today when the joiner can dial one of the minter's own interface addresses. Two people on one LAN or one Tailscale network can call each other. Two people behind ordinary home routers cannot: their links carry private addresses that mean nothing outside each home.

The listening test passed (spatial was clearly better than centred), so the next product goal is a live group call. The user chose to make two-person calls work between ordinary homes first, without asking guests to install Tailscale.

This delivers the fallback already settled in `docs/decisions.md`, decision 1: dial directly, and when that fails, exchange one code by hand. No testers are available, so every behaviour must be verifiable on one machine.

## Goals

- Two people behind separate, ordinary home routers can hold a secure call without Tailscale, port forwarding, or a Resonance server.
- Joining stays automatic when the direct route already works. The reply code appears only when it is needed.
- The reply takes one copy and one paste: the joiner copies it, the minter pastes it, and the call connects.
- One link lasts for the whole call. A hiccup reconnects by itself, without a new link or code, unless someone's public address changed.
- A route that cannot work fails visibly within a bounded time.
- Simulated friendly, strict, and double-layered routers prove the behaviour repeatably on one machine.

## Non-goals

- Relays or TURN. Some strict networks still cannot connect (`docs/decisions.md`, decision 2).
- UPnP port mapping. It could remove the reply code for some minters and is the obvious next improvement, but many routers disable it, so it cannot replace this flow.
- IPv6, ICE restart, and following either person to a new network mid-call.
- Keeping a link alive after the minter quits the app.
- More than two people. The creator-led group room follows, and passes later introductions over connections that already exist.
- Packet-loss concealment and the growing playout delay found while testing outages. Both are recorded in `TODO.md`.

## Key discoveries

- **Private-only links fail between homes.** With two simulated home routers that do not route private addresses, the joiner reported `unreachable` in 36 ms. The link held only the minter's private and loopback endpoints. Real routers often drop the attempt silently instead, which the bootstrap reports as a timeout after 3 s (`src/net/direct/bootstrap.rs:26`, `runtime.rs` `map_bootstrap_error`).
- **Router behaviour has two parts.** *Mapping* decides whether one socket keeps one public port. *Filtering* decides which outside addresses may send to that port. A throwaway UDP probe connected through two routers with stable mappings and strict filtering, and failed when either mapping changed per destination.
- **At least one real home looks friendly.** The user's router gave one socket the same public port towards two public STUN servers. That is evidence of a stable mapping, not proof, and says nothing about filtering. In October, Tailscale made a direct connection between the user's home and the friend's.
- **str0m can negotiate from short codes.** A throwaway spike connected two str0m peers using our media profile. The minter rebuilt the joiner's offer, and the joiner rebuilt the minter's answer, from fixed text plus credentials, fingerprints, candidates, and the two media identifiers. SSRCs were not needed. The joiner started ICE on the minter's first packet, 90 s after making its offer, and audio and control then flowed both ways. A wrong fingerprint was refused before media. This supports the approach, not production compatibility: the rebuilt answer copied its candidate lines from the real one, and neither our engine nor our SDP validation was involved.
- **str0m's direct API does not fit.** It leaves a media's remote payload types empty with no public setter (`str0m-0.21.0/src/media/mod.rs:508`), and the frame writer the engine uses depends on them (`src/media/writer.rs:51`).
- **Our own validation blocks public candidates.** SDP parsing accepts host candidates only (`src/net/direct/sdp.rs:323`), and datagrams from or to addresses outside the remote candidate set are rejected (`handle_datagram` and `validate_transmit`, `src/net/direct/runtime.rs`).
- **Too many host addresses would discard the public route.** `is` keeps the 100 highest-priority pairs and ranks host pairs above public ones (`is-0.10.0/src/agent.rs:918`, `candidate.rs:461`). Ten addresses on each side already fill the list.
- **ICE cannot wait for a person.** Checks run out after roughly 22 s.
- **Admission lives inside TCP signalling.** The single joiner vacancy is created by `run_signalling` and committed only through its reservation (`src/net/direct/runtime.rs`). A minter whose attempt expires returns to waiting without telling anyone.

## Proposed approach

### Finding the public address

A STUN request goes out from the UDP socket bound to the default-route address, and the public address it learns becomes one server-reflexive candidate whose base is that socket. It is not a new socket. The servers are `stun.cloudflare.com:3478` and `stun.l.google.com:19302`; two different answers suggest a strict router. Resonance parses these replies itself, because `is` accepts only authenticated ICE messages.

- Headless runs ask only when `--reply` is given. The app asks whenever it prepares a link or a reply code.
- The minter asks when minting. The joiner asks only once it needs a reply code, so a joiner that connects directly never contacts a STUN server.
- Name lookup and both requests share a 2 s budget and never run on the UI thread. On failure the call continues with the addresses it has.
- If the two servers report different addresses, the first server's answer is advertised and the strict-router warning is set.
- While its link is waiting, the minter repeats the request every 15 s to keep the router's mapping open. The link is stale only when the same server later reports a different address from the one it gave for this link. The minter is then told to share a new link, and the next mint creates it, replacing the cached one even if the local addresses are unchanged. A missing reply is not a change.
- Each side offers at most 8 host addresses and 1 public address. That is at most 72 distinct pairs, so no public route is discarded. The other side's public address is tried first, because a code exists only when the private ones could not be dialled. With 8 addresses on each side, this cut connection time from 7.2 s to 1.1 s in the simulated homes.

The STUN operator sees the user's public address and that a request was made, but nothing about the call.

### Link v2

The link gains the minter's UDP candidates and DTLS certificate fingerprint, alongside the existing secret and TCP endpoints. A typical home link grows to roughly 150 characters. The secret, certificate, and UDP sockets are created with the link and live as long as it does, across every attempt made through it. The certificate named by the link is checked on both routes: a direct join is refused if the minter's answer carries a different fingerprint. v1 links are rejected as unsupported.

### When a reply code is offered

The joiner dials the TCP endpoints as today. On a join the user asked for, it offers a reply code only when **no endpoint gave an authenticated response**: every one was refused, unreachable, timed out, or answered without proving it holds the link secret. An authenticated `Busy`, `Full`, `Reject`, or `Ready` proves the direct route works, so its result is reported as today.

Automatic redials after a lost direct call keep today's behaviour and never produce a code, so a brief local outage does not become a manual join.

### Reply code

A reply code starts with `resonance://reply/`, is roughly 170 characters, and carries a random 16-byte nonce, the joiner's candidates, its certificate fingerprint, and the two media identifiers from its offer, followed by an authentication tag.

- The tag covers the whole reply and the complete link, under a key derived from the link secret for this purpose only. A code for another link, or a changed code, fails.
- Both sides derive the ICE credentials for each role from the link secret and the nonce, with separate labels.
- Each side rebuilds the other's SDP from a fixed template and passes it through the existing SDP validation, so the media profile, roles, and control channel stay the same as a direct call. The joiner remains the offerer.
- A code identifies one guest and stays valid while that guest's app keeps waiting. If an attempt never reached the guest, pasting the same code starts another. This is safe because only the minter can paste a code, and only the guest holding the matching private key can complete the call it starts.

**Trust boundary.** The link is still the credential. Anyone holding it can join, by either route, and anyone who can replace it before it reaches the guest can impersonate the minter, as today. A reply code alone admits nobody. Someone who sees both codes could race to join, but cannot decrypt a call between the two real peers.

### Connecting

1. The joiner shows its code and sends a small packet from its default-route socket, or its highest-ranked bound socket when there is none, to each of the minter's candidates every 5 s. This opens its own router for the minter.
2. The minter pastes the code. A valid code takes the same single vacancy that TCP joins use. If the vacancy is reserved or occupied, the paste is refused with "busy" or "full".
3. The minter starts ICE immediately. Its first checks open its own router.
4. The joiner starts ICE on the first authenticated contact: a STUN binding request from one of the minter's candidates, with this code's username and a valid integrity check under its password. Everything else is ignored and leaves the joiner waiting. str0m exposes the parsing and verification this needs (`is-0.10.0/src/stun.rs:392`). Until then the joiner's engine is not polled, because polling starts DTLS's 40 s connection timer.
5. The call is ready when the existing secure-readiness rules pass. Nothing is announced and no audio is played before then.

**Clocks.** The two sides cannot see each other until packets flow, so each has its own:

| Side | Starts | Ends | Result |
| --- | --- | --- | --- |
| Minter | valid paste | 10 s without secure readiness | "Could not connect"; vacancy released; same link keeps listening |
| Joiner, no contact | code shown | 10 min | "Nobody connected"; code abandoned |
| Joiner, after contact | first authenticated contact | 10 s without secure readiness | "Could not connect"; shows a new code for the same link |

After an attempt that never reached the joiner, the minter can paste the same code again. If the joiner has cancelled or expired, the minter cannot know, so pasting simply fails after 10 s.

### Reconnecting after a hiccup

A call that used a reply code keeps its encrypted connection through an interruption and resumes it. ICE is told to keep checking a silent path for about 10 minutes instead of giving up after about 25 s. Its checks, sent every 5 s by both sides, also reopen both routers. No codes, new handshake, or attempt bookkeeping are involved. Direct calls keep today's shorter limit and automatic redial.

- Both sides report "Reconnecting" after 12 s without a confirmed round trip, and "Reconnected" when round trips resume. Merely receiving packets proves nothing, because an outage can affect one direction only.
- Audio stops being sent while reconnecting. Otherwise more than 32,768 lost packets, about 5.5 minutes, would make str0m discard everything that followed.
- A deliberate leave ends the call at once.
- While reconnecting, each side checks its public address again:

| What changed | What happens |
| --- | --- |
| Nothing | The same call resumes |
| Guest's address | Guest's app shows a new reply code for the **same link** |
| Minter's address | The link is stale, and the minter is asked to share a new one |

- Having no network is not a change: the call waits for it to return. Only a different default route or public address that lasts at least 6 s counts.
- While reconnecting, the minter can paste a new code, which replaces the interrupted guest. Otherwise a guest who restarted the app would find the room full.

The last case in the table cannot be avoided without a server or a forwarded port, because the link holds the only address the guest knows. UPnP is a possible later help, although the user's own router advertises it without a working description page. In the future group room, members still connected to both people can pass on a changed address.

### Interface

- **Joiner:** a window shows "Send this reply code to the person who invited you", with a copy action, the time left, and a cancel action.
- **Minter:** while listening or reconnecting, `[r]` opens a paste editor. A failed attempt shows a message and leaves the link listening.
- **Reasons:** a replacement code says why it is needed inside the window, because a message beside it was easy to miss.
- **Leaving a dead call:** while reconnecting, either side can start a new link or join, which ends the interrupted call.
- **Ended calls:** a reply-code call that ends shows "Call ended" and does not redial.
- **Possible strict router:** the window adds "Your network may block direct calls". It is a warning, not a refusal.
- **Headless:** `--reply FILE` works for both roles. A joiner writes its code there when one is needed. A minter reads one when it appears, reports a failed attempt as an event, and waits for a different code. Without `--reply`, an unreachable headless joiner exits `1` as today.
- **Tests:** `--stun HOST:PORT` replaces both servers, so no automated test contacts the internet.

The reply code is handled like the link: clipboard, or an owner-only file, and never the session log. The log records STUN results, a suspected strict router, a stale link, and each reply code produced, accepted, refused with its reason, or failed.

### Work taken from the resilience plan

This spec takes over three tasks from the paused `docs/2026-10-05_real-network-resilience/spec.md`: Task 11 (rank addresses, capped at 8 rather than 10), Task 12 (discover addresses for each mint and join, with the stale-link rule above), and Task 14 (join without blocking). It also replaces that plan's manual two-Mac checklist with automated topology tests.

## Key decisions & tradeoffs

- **One reply code, not two.** Putting the minter's fingerprint and candidates in the link costs a longer link and saves a second round of copying. Rejected: pasting full offers and answers, which are longer and need two exchanges.
- **Direct dialling stays first.** LAN and Tailscale calls keep their one-step join.
- **Public STUN servers by default.** This is a small outside dependency, consistent with "no managed servers". Rejected: running our own, and asking users to look up their address.
- **Rebuild SDP rather than use str0m's direct API.** It keeps one media path and one validator for both routes. The cost is a fixed template that must match str0m's output, so a test compares it with a real offer and answer.
- **STUN from one socket.** Rejected: asking from every address, which adds candidates and traffic for routes that rarely differ.
- **Reusable codes, not single-use.** An earlier draft spent each code after one attempt, which forced new codes after every hiccup for little protection. 
- **Wait, rather than reconnect.** An earlier draft started numbered new attempts after a loss. Keeping one patient connection needs no extra protocol and cannot leave two attempts overlapping. The cost is that a guest whose app has died holds the seat until replaced or for 10 minutes.
- **Keep signalling manual.** Rejected: a public message service to pass the reply automatically. It would remove the paste, but adds a dependency that sees who is calling and when.

## Risks / unknowns

- **Router variety.** Simulated routers cover the main behaviours, not real firmware. Only real homes settle it.
- **Mapping lifetime while waiting.** Some routers forget an idle mapping within 30 s. The repeat interval must beat that, and the simulation should use a short timeout to prove it.
- **Two people on the same LAN using public candidates.** Some routers cannot loop traffic back to themselves. Private candidates must stay in both codes so this still connects.
- **Guests behind strict networks.** Mobile hotspots and corporate Wi-Fi often fail. If that proves common, UPnP and then a relay are the next options.
- **Template drift.** A str0m upgrade could change the SDP it generates. The comparison test catches that before release.
- **Joining the same link twice in quick succession.** If a join is replaced just after the minter answered it, that seat stays reserved for up to 10 s. The second join shows "Redialling" and succeeds when it frees.
- **No public address found.** The link then works only on the local network. The app says so, and pressing `l` again makes a new link, which replaces the first.
- **Default route through a VPN.** The public address would then be the VPN's. The call may still work, and the log shows what was used.

## Phases

Each phase is one PR.

1. **Headless call between two homes.** An in-process test comes first. It goes from codes alone to two-way audio and control, through the production engine and SDP validation, copying nothing else between the peers, and covers a slow paste and a minute without network. Then come STUN discovery, link v2, reply codes through files, their log events, and the router topology below. *Demonstrable:* `just verify-topology` connects two headless peers behind separate routers.
2. **The same call from the TUI.** Non-blocking join, both windows, reconnecting messages, a new code after the guest's address changes, replacing an interrupted guest, and the stale-link notice. *Demonstrable:* existing app test doubles drive both roles through copy, paste, cancel, expiry, refusal, retry, and reconnecting without audio devices. The full app also runs for both people in the simulated homes, in scripted terminals with a silent sound card.

**Router topology.** Each home is a network namespace behind its own router namespace, all inside one container, with coturn as the STUN server. Private addresses are never routed between homes, and the test first proves that. All routers filter by address and port.

| Fixture | Mapping | Expected |
| --- | --- | --- |
| Friendly and friendly | stable | connects |
| Double-layered friendly and friendly | stable at both layers | connects |
| Friendly and strict | strict side changes port per destination | visible failure |
| Strict and strict | both change port per destination | visible failure |

Router UDP state expires after 30 s in every fixture. A separate check proves an unrefreshed mapping really does expire, and the delayed-paste test checks each router still remembers its own side. Linux reuses an expired port, so connecting alone would not prove the refresh works.

**Optional check after Phase 1, not a delivery gate:** call this Mac from a GitHub-hosted runner over the real internet, with no Tailscale. This has not been tried, and hosted runners may sit behind strict routers. A failure there is evidence about that network, not automatically a defect.

## Acceptance criteria

- Both connecting fixtures reach secure readiness with one reply code, including one pasted after 60 s, and each sink contains the other peer's audio.
- Both failing fixtures end with the minter reporting failure 10 s after the paste and still listening. The joiner stops within 10 minutes; tests shorten that limit in process rather than waiting.
- A peer with 8 host addresses still connects when only its public address is reachable.
- LAN, loopback, and existing topology calls connect with no reply code and no STUN request from the joiner.
- With no STUN server reachable, minting takes at most 2 s longer and LAN calls still connect.
- A silent router (dropped connection attempts) leads to a reply code. An authenticated busy, full, or rejected result does not, and neither does an automatic redial.
- After a failed attempt, the same code pasted again connects once the route works.
- With both public addresses unchanged, a 60 s outage ends with the same call resumed, audio both ways, and nothing copied.
- If either public address changes during an interruption, that is detected and logged (Phase 1). The guest is then shown a new code for the same link, and the minter is told the link is stale (Phase 2).
- A deliberate leave by either side is not followed by reconnecting, and the link then admits another guest.
- Changed codes and codes for another link are refused. Substituting either fingerprint fails before any announcement or audio, on the direct route as well as by reply code. A binding request with the right username but a bad integrity check leaves the joiner waiting. A fresh code then connects through the same listener.
- A paste during a TCP join, or while a call is active, is refused and does not disturb it.
- No session log, headless output, or diagnostic contains a link, reply code, secret, fingerprint, or ICE credential. The TUI shows the link and codes only in the windows meant for them.
- `just verify-all` passes.
