# Spec: Joining over the open internet

> **Draft.** Awaiting user approval.

## Context

A call only connects today when the joiner can dial one of the minter's own interface addresses. Two people on one LAN or one Tailscale network can call each other. Two people behind ordinary home routers cannot: their links carry private addresses that mean nothing outside each home.

The listening test passed (spatial was clearly better than centred), so the next product goal is a live group call. The user chose to make two-person calls work between ordinary homes first, without asking guests to install Tailscale.

This delivers the fallback already settled in `docs/decisions.md`, decision 1: dial directly, and when that fails, exchange one code by hand. No testers are available, so every behaviour must be verifiable on one machine.

## Goals

- Two people behind separate, ordinary home routers can hold a secure call without Tailscale, port forwarding, or a Resonance server.
- Joining stays automatic when the direct route already works. The reply code appears only when it is needed.
- The reply takes one copy and one paste: the joiner copies it, the minter pastes it, and the call connects.
- A route that cannot work fails visibly within a bounded time.
- Simulated friendly, strict, and double-layered routers prove the behaviour repeatably on one machine.

## Non-goals

- Relays or TURN. Some strict networks still cannot connect (`docs/decisions.md`, decision 2).
- UPnP port mapping. It could remove the reply code for some minters and is the obvious next improvement, but many routers disable it, so it cannot replace this flow.
- IPv6, ICE restart, mid-call address changes, and recovering a lost internet call without a new reply code.
- More than two people. The creator-led group room follows, and passes later introductions over connections that already exist.
- Packet-loss concealment and the growing playout delay found while testing outages. Both are recorded in `TODO.md`.

## Key discoveries

- **Private-only links fail between homes.** With two simulated home routers that do not route private addresses, the joiner reported `unreachable` in 36 ms. The link held only the minter's private and loopback endpoints.
- **The simulation behaves like real routers.** A UDP probe through two address-translating routers connected when both kept one public port per socket, and failed when either router was strict (a different port for each destination).
- **At least one real home is friendly.** The user's router gave one socket the same public port towards two public STUN servers. In October, Tailscale made a direct connection between the user's home and the friend's, so a route between those homes exists.
- **str0m already has the pieces.** It accepts server-reflexive candidates (`is-0.10.0/src/candidate.rs:256`), preset ICE credentials (`str0m-0.21.0/src/config.rs:78`), and a preset DTLS certificate (`str0m-0.21.0/src/config.rs:120`). It does not contact STUN servers itself.
- **Our own validation blocks them.** SDP parsing accepts host candidates only (`src/net/direct/sdp.rs:323`), and datagrams from addresses not in the remote candidate set are discarded (`handle_datagram`, `src/net/direct/runtime.rs`).
- **Signalling needs a reachable TCP listener.** The offer and answer travel over a TCP connection to the minter, which a home router blocks. A one-paste flow therefore needs the link itself to carry everything the joiner must know about the minter.
- **ICE gives up long before a person pastes a code.** Checks exhaust their retransmits after about 22 s, so neither side can start ICE and simply wait.

## Proposed approach

### Finding the public address

Before minting or joining, each side sends a STUN binding request from the same UDP socket the call will use, and adds the public address it learns as a server-reflexive candidate. The default server is `stun.cloudflare.com:3478`, with `stun.l.google.com:19302` as a second. Asking both also reveals a strict router, because the two answers differ.

STUN failure is not fatal. The call falls back to the addresses it has, as today. The STUN operator sees the user's public address and that a request was made, but nothing about the call.

### Link v2

The link gains what the joiner needs to connect without a reply from the minter: the minter's UDP candidates and its DTLS certificate fingerprint, alongside the existing secret and TCP endpoints. A typical home link grows to roughly 150 characters. The certificate and UDP sockets live as long as the link. While listening, the minter repeats its STUN request often enough to keep the router's mapping open.

v1 links are rejected as unsupported. Nobody depends on them.

### Joining

1. The joiner dials the link's TCP endpoints exactly as today. If that works, nothing else changes.
2. If every endpoint is unreachable, the joiner produces a **reply code**: a random nonce, its candidates, its own certificate fingerprint, and an authentication tag keyed from the link secret. It is roughly 170 characters and starts with `resonance://reply/`.
3. The joiner sends a small packet to each of the minter's candidates every few seconds, which keeps its own router open for the minter. It waits up to 10 minutes.
4. The minter pastes the code. If the tag is valid, it starts ICE towards the joiner's candidates. The joiner starts its own ICE when the first packet from the minter arrives.
5. Both sides derive the ICE credentials from the link secret and the nonce, and each checks the other's DTLS certificate against the fingerprint it was given. From there the call is the same as today's.

A code with a bad tag, or one made for a different link, is refused without affecting the listener. If ICE has not connected within the existing readiness deadline, both sides report the failure, and the minter returns to listening on the same link.

Busy and rejected results from a minter that did answer never produce a reply code.

### Interface

- **Joiner:** when direct dialling fails, a window shows "Send this reply code to the person who invited you", with a copy action, the time left, and a cancel action.
- **Minter:** while listening, `[r]` opens a paste editor for a reply code.
- **Strict router detected:** the window adds "Your network may block direct calls". It is a warning, not a refusal.
- **Headless:** `--reply FILE` works for both roles. A joiner writes its code there when needed; a minter reads one when it appears. `--stun HOST:PORT` overrides the servers so tests never touch the internet.

The reply code is handled like the link: it goes to the clipboard, or to an owner-only file, and never into the session log. The log gains the STUN results, whether the router looks strict, and when a reply code was produced or accepted.

### Work taken from the resilience plan

`docs/2026-10-05_real-network-resilience/spec.md` is paused after its Task 7, with Task 5 not started. This spec takes over the parts it needs:

- Task 11 (rank and cap addresses), which also keeps links short.
- Task 12 (discover addresses for each mint and join).
- Task 14 (join without blocking), because a joiner may now wait minutes.

That plan rejected Docker fault tests in favour of a two-Mac checklist. With no testers, that decision is reversed, and the first outage tests have landed in `tests/isolated_direct_link_e2e.rs`.

## Key decisions & tradeoffs

- **One reply code, not two.** Putting the minter's fingerprint and candidates in the link costs a longer link and saves a second round of copying. Rejected: pasting full offers and answers, which are longer and need two exchanges.
- **Direct dialling stays first.** LAN and Tailscale calls keep their one-step join.
- **Public STUN servers by default.** This is a small outside dependency, consistent with "no managed servers". Rejected: running our own, and asking users to look up their address.
- **Fingerprints on both sides.** Someone who only observes both codes can try to join, as with today's link, but cannot decrypt the call.
- **Keep signalling manual.** Rejected: a public message service to pass the reply automatically. It would remove the paste, but adds a dependency that sees who is calling and when.

## Risks / unknowns

- **Router variety.** Simulated routers cover the main behaviours, not real firmware. Only real homes settle it.
- **Mapping lifetime while waiting.** Some routers forget an idle mapping within 30 s. The repeat interval must beat that, and the simulation should use a short timeout to prove it.
- **Two people on the same LAN using public candidates.** Some routers cannot loop traffic back to themselves. Private candidates must stay in both codes so this still connects.
- **Guests behind strict networks.** Mobile hotspots and corporate Wi-Fi often fail. If that proves common, UPnP and then a relay are the next options.
- **Starting ICE at different moments.** The joiner starting on the minter's first packet is unproven with str0m. It is the first thing Phase 1 must demonstrate.

## Phases

Each phase is one PR.

1. **Headless call between two homes.** STUN discovery, link v2, reply codes through files, and a Docker topology with a STUN server and two routers. *Demonstrable:* `just verify-topology` connects two headless peers behind separate friendly routers and both hear audio. A strict router ends in a visible failure within its deadline. A delayed paste of over a minute still connects, with router mappings set to expire after 30 s. A double-layered friendly router connects.
2. **The same call from the TUI.** Non-blocking join, the reply window, the paste editor, the strict-router warning, and session log entries. *Demonstrable:* on one machine, a TUI minter accepts a code from a headless joiner behind a simulated router, driven through a terminal by an automated test where no microphone is needed, and by hand otherwise.

**Feedback checkpoint after Phase 1:** call this Mac from a GitHub-hosted runner over the real internet, with no Tailscale. This has not been tried, and hosted runners may sit behind strict routers. A failure there is evidence about that network, not automatically a defect.

## Acceptance criteria

- Peers behind separate friendly routers, single or double-layered, reach secure readiness with one reply code, and both sinks contain the other's audio.
- With any strict router in the path, both peers report a failure within the readiness deadline and the minter keeps listening.
- LAN, loopback, and existing topology calls connect with no reply code.
- A tampered code, a code for another link, and a reused code are refused, and the next valid code still works.
- With no STUN server reachable, LAN calls still connect.
- No session log, stdout, or stderr contains a link, reply code, secret, fingerprint, or ICE credential.
- `just verify-all` passes.
