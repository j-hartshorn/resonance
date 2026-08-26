# Spec: Secure six-person group voice

## Context

Resonance’s target is a six-person conversation with sticky hexagon seats, direct end-to-end encrypted media, preserved overlap, and transparent mix protection (`docs/vision.md:27-31`). The experiment needs multiple remote voices at distinct positions before spatial and centred rendering can be compared meaningfully (`docs/vision.md:40-45`).

The current product is a complete secure **pair** tracer. One minter and one joiner establish capability-authenticated WebRTC, exchange Opus audio, recover pair loss, and occupy seats `0` and `1` (`docs/decisions.md:53`). That pair is heard at `0°`, so the live spatial and centred lanes use the same BRIR (`src/net/direct/engine.rs:153`, `src/net/direct/engine.rs:476`).

The one-peer assumption crosses the whole call path: one `DirectSession`, one engine, one inbound renderer, one playout ring, one scalar status, one headless lifecycle, and one participant view (`src/net/direct/session.rs:372`, `src/net/direct/runtime.rs:1722`, `src/net/peer_audio.rs:29`, `src/audio/playback.rs:644`, `src/app.rs:168`, `src/headless/direct.rs:394`, `src/ui/layout.rs:47`). Group voice therefore cannot be delivered by raising an admission limit; it requires a room model, pair introductions, capture fan-out, independent inbound lanes, and a protected group mix.

This change delivers the settled six-seat room through three independently demonstrable phases:

1. A three-person secure headless triangle proves full-mesh admission and two-voice spatial output.
2. The TUI widens to a usable six-person room with names, roster controls, and per-peer volume.
3. Leaderless admission, clean departure, recovery, partitions, and concurrent joins complete the decentralised lifecycle.

The existing WebRTC pair transport, capability security, Opus codec, BRIR renderer, seat geometry, and headless seams remain evidence and implementation building blocks. The app-level two-person policy and v1 invitation format are replaced rather than retained.

## Goals

- Support one ephemeral room of up to six members, with one direct authenticated DTLS-SRTP connection for every member pair and no media relay.
- Assign committed members sticky seats `0`–`5`, use the lowest-numbered vacancy for each join, preserve every existing seat under churn, and reject a seventh member visibly.
- Let any committed member mint one stable reusable invitation which dies with that member; use it to admit a newcomer atomically only after the newcomer has secure direct edges to every committed member.
- Mix up to five remote voices through their listener-relative BRIRs while preserving the existing spatial, centred, and dry comparison, fixed mix headroom, transparent peak protection, and manual per-peer receive volume.
- Keep the room useful through independent pair loss, clean departure, process interruption, and recoverable network changes whenever a strict-majority component remains, without making any member a permanent coordinator or allowing a no-quorum fork.
- Make the room observable through a six-seat TUI roster and peer-addressable headless events, with no capability, pair-grant, SDP, or control secret entering the roster, events, or ordinary diagnostics; only the explicit invitation action may reveal that member’s own capability.

## Non-goals

- STUN-derived candidates, UPnP, TURN, relays, IPv6, Internet-reachability claims, or the settled manual paste-back fallback. This spec delivers the directly reachable IPv4 LAN room; paste-back remains deferred to the real-networks rung rather than rejected.
- Adaptive jitter buffering, packet-loss concealment, Opus FEC, retransmitted audio, VAD, DTX, or changed Opus frame duration and bitrate.
- Automatic microphone gain, adaptive loudness matching, compression, or noise suppression. The settled light capture processing remains deferred gain/noise work; this spec neither implements nor rejects it. Speaker priority, gating, and ducking remain prohibited.
- Accounts, durable identity, verified names, persistent rooms, roster storage across process restarts, or DHT discovery.
- Selective removal or moderation. Ejecting someone still means every desired member leaves for a newly created room.
- Audio forwarding through another member, partial admission, or admitting a newcomer who cannot connect directly to every committed member.
- Byzantine protection against an already admitted malicious member. The protocol prevents stale, unauthenticated, and conflicting state from committing, but admitted members remain inside the room’s trust envelope.
- Automatic merging of independently progressed room partitions.
- Membership liveness without a strict-majority component. In particular, either singleton of a two-member unclean split freezes rather than self-electing; letting both progress safely would require an external witness or authoritative tie-breaker.
- Compatibility with v1 two-person invitations after the TUI migration is complete.

## Key discoveries

- `DirectSession` owns one worker and one `Idle | Minter | Joiner` role, while `DirectStatus::SecurelyConnected` contains exactly one peer (`src/net/direct/session.rs:62-137`, `src/net/direct/session.rs:366-378`). Group policy should replace this app-level module rather than wrap six copies of it.
- The runtime owns one active `Engine`, one remote-candidate set, one inbound renderer, one reservation, and one occupancy (`src/net/direct/runtime.rs:1709-1732`). Its socket and command machinery is reusable, but its ownership model is pair-shaped.
- `Engine` already isolates one SDP/ICE/DTLS-SRTP/RTP/control connection, but fixes seats from offer/answer role and renders every inbound packet as `Direction::Ahead` (`src/net/direct/engine.rs:95-118`, `src/net/direct/engine.rs:146-154`, `src/net/direct/engine.rs:466-477`). A group edge needs expected member and seat state supplied by membership policy.
- The current admission state is one scalar `Vacant | Reserved | Occupied` vacancy (`src/net/direct/bootstrap.rs:331-402`). The bounded reservation pattern is reusable; the two-person capacity policy is not.
- `InboundRenderer` already owns the right per-peer DSP state: decoder, output resampler, centre convolver, directional convolver, fade, reset, and overflow accounting (`src/net/peer_audio.rs:29-49`). It currently writes directly into the one global playout producer.
- Live playback owns one quintet ring and one reset generation; any inbound reset clears the complete ring (`src/audio/playback.rs:340-365`, `src/audio/playback.rs:848-887`). Group playout needs independently resettable peer lanes before summing.
- The dry lane uses `1/√2` to match duplicated-mono energy to unit-energy stereo BRIRs (`src/tuning.rs:47`, `src/net/peer_audio.rs:129`). Offline rendering has a shared `-1 dBFS` peak ceiling, but live playback has no peak protection (`src/tuning.rs:43`, `src/audio/spatial.rs:58-64`, `src/audio/playback.rs:864-887`).
- The six-seat ordinal-to-vertex geometry and all five listener-relative BRIR directions already exist and are reciprocity-tested (`src/seat.rs:1-45`).
- The settled wire budget is about `0.4 Mbps` upload for five Opus peers at the current 10 ms framing (`docs/decisions.md:21-23`, `docs/decisions.md:63-65`). The unmeasured constraints are CPU, timer scheduling, and realtime mixing across five pair engines.
- The secure headless source, sink, event log, process E2E, and isolated-host Docker test already exercise the production binary without audio hardware (`docs/testing.md:5-11`, `docs/testing.md:57-145`). They are the shortest outside-in path to a real three-member proof.
- Active backlog items already name full mesh, roster state, per-peer volume, gain management, signal handling, adaptive loudness, and group seat admission (`TODO.md:14-15`, `TODO.md:26-34`).

## Proposed approach

### Deep group-call seam

Replace the application-facing `DirectSession` with one deep group-call module. Its small interface covers room creation and invitation minting, invitation validation and joining, capture submission, local mute, state snapshots, clean leave, and shutdown. The TUI and headless runner remain driving adapters; neither manages pair attempts, pair grants, roster revisions, votes, capture fan-out, or playout lanes.

The module owns room and membership policy. A private pair-transport port translates that policy into the existing bounded TCP bootstrap and one `str0m` connection per remote member. A private realtime-playout port gives each remote member an independently resettable lane and hides audio-callback mixing. Both ports have production adapters and useful behavioural fakes; internal engine, timer, ring, and consensus seams remain private.

Do not put group policy above six existing `DirectSession` values. Its role switching, cached pair capability, fixed seats, scalar recovery, and one-worker status are the behaviour being replaced. Reuse the capability, bootstrap, SDP, WebRTC engine, direct runtime, and peer-audio implementation below that policy where their pairwise contracts still apply.

### Room, member, and roster model

A room has a random 16-byte identifier and no durable storage. Each process creates an ephemeral Ed25519 signing key; its 32-byte verifying key is the room-scoped member identifier and is encoded as 43-character unpadded Base64url in events. The key origin-authenticates forwarded room control but proves no human identity. A process restart creates a new key and must join again.

The committed roster contains a `u64` revision and up to six entries ordered by seat. Each entry contains one seat byte and one member verifying key. The canonical roster digest is SHA-256 over `resonance/roster/v1\0`, room identifier, revision, count, and those ordered entries. Display name, mute, route, connection, and listener-local gain are deliberately outside the roster digest.

Seat ordinals remain the settled `[0, 3, 5, 2, 4, 1]` vertex mapping. Creating a room assigns its creator seat `0`. Each committed join takes the lowest-numbered vacant seat. A pending reservation consumes its candidate seat for capacity checks. A member never changes seat; a committed departure creates a vacancy without moving anyone else.

A roster revision changes only for admission or departure. Member-owned name and mute updates carry that member’s signature and monotonic member-local sequence; they do not compete for seat assignment. Per-peer receive volume is listener-local and never enters the network protocol.

### Authenticated roster control

Room control uses one `RGC1` canonical binary envelope. Integers are unsigned big-endian. A signed object is `frame_len u32`, magic `RGC1`, object type `u8`, payload, author verifying key `[u8; 32]`, and signature `[u8; 64]`; `frame_len` equals the bytes after itself; the complete frame is at most 16,384 bytes. The signature input is `resonance/group-control/v1\0` followed by magic, type, payload, and author key. Variable bytes use a `u16` length. Collections declare a `u8` count and sort by the complete canonical member key or pair-key tuple. Booleans accept only `0` or `1`; mutation kinds are admission `1`, clean leave `2`, and unreachable departure `3`; departure reasons are unreachable `1` and partition removal `2`.

The bounded signed object types and their ordered payload fields are:

| Code | Object | Ordered payload fields |
| --- | --- | --- |
| `0x01` | `Profile` | room ID, member sequence `u64`, display-name bytes |
| `0x02` | `Mute` | room ID, member sequence `u64`, boolean byte |
| `0x03` | `PairHello` | room ID, parent revision and digest, admission ID or all-zero committed marker, member key, seat, Profile digest |
| `0x10` | `Reserve` | room ID, parent revision and digest, random admission ID `[u8; 16]`, ballot counter `u64`, proposer key, newcomer key, newcomer Profile digest, candidate seat |
| `0x11` | `ReserveAccept` | room ID, parent revision and digest, admission ID, ballot counter, proposer key, SHA-256 `Reserve` digest |
| `0x12` | `PairGrant` | room ID, parent revision and digest, admission ID, SHA-256 join-transcript digest, issuer and newcomer keys and seats, endpoint count and sorted issuer endpoints |
| `0x13` | `EdgeReady` | room ID, parent revision and digest, admission ID, sorted pair member keys, SHA-256 `PairGrant` digest |
| `0x14` | `SuccessorVote` | room ID, parent revision and digest, ballot counter and proposer key, successor revision and digest, mutation kind byte, mutation digest `[u8; 32]` |
| `0x15` | `Prepare` | room ID, parent revision and digest, ballot counter and proposer key |
| `0x16` | `Promise` | room ID, parent revision and digest, promised ballot, accepted flag, then if accepted its ballot, successor revision and digest, mutation kind and digest |
| `0x17` | `JoinAuthorise` | room ID, parent revision and digest, successor revision and digest, `Reserve` digest |
| `0x20` | `LeaveIntent` | room ID, parent revision and digest, successor revision and digest, member sequence `u64`, member key |
| `0x21` | `DepartureVote` | room ID, parent revision and digest, ballot counter and proposer key, successor revision and digest, departed-member count and sorted keys, departure-reason byte |

Canonical roster bytes are revision `u64`, entry count `u8`, then each seat byte and member key in seat order. Certificates use `frame_len u32`, magic `RGC1`, certificate type, and payload, with no outer author or signature. `AdmissionCommit=0x30` contains the successor roster, one length-prefixed `Reserve`, `Profile` count and frames, `PairGrant` count and frames, `ReserveAccept` count and frames, `EdgeReady` count and frames, one length-prefixed `JoinAuthorise`, then `SuccessorVote` count and frames. Counts are respectively at most six, five, five, ten, and five. `CleanCommit=0x31` contains the successor roster, one length-prefixed `LeaveIntent`, and up to six `SuccessorVote` frames. `DepartureCommit=0x32` contains the successor roster and up to six `DepartureVote` frames. Every embedded frame is the original canonical signed bytes; proof arrays sort by author key and reject duplicate authors. The complete certificate is at most 16,384 bytes.

A valid admission certificate contains one valid signed Profile from every successor member, one matching grant from each parent member, every parent member’s reservation acceptance, two edge attestations per grant, the newcomer’s exact `JoinAuthorise`, and matching `SuccessorVote`s from a strict majority of the parent roster at one ballot. A clean certificate removes only its intent author and has matching successor votes from a strict majority of the parent; the leaver may be one of them. An unreachable certificate has matching `DepartureVote`s from a strict majority at one ballot. All certificate digests, mutation fields, signers, pair sets, seats, and parent/successor rosters agree exactly.

Every signed-object digest is SHA-256 over `resonance/group-object-digest/v1\0` followed by canonical bytes from magic through signature, excluding only `frame_len`. The join-transcript digest is SHA-256 over the exact `JoinHello` signature input defined below. A vote’s mutation digest is the `Reserve` digest for admission, the `LeaveIntent` digest for clean leave, or SHA-256 over `resonance/departure/v1\0`, room ID, parent revision and digest, departed-member count and sorted keys, and reason for an unreachable departure. These rules also apply to embedded objects; an implementation never re-encodes an alternative representation.

Ballots are ordered by `(counter, proposer key)`. A member’s next counter is one greater than every counter it has authored, promised, or accepted for that parent revision; process restart creates a new member key rather than reusing lost ballot state. Accepting `Reserve` starts a local 10-second lease. No wall-clock or remote timestamp is trusted: before final roster voting, a reservation or pair grant is live only while the receiver holds that lease. A higher reservation ballot, committed successor, explicit abort, or local expiry supersedes an unaccepted reservation and closes its provisional pairs. Delayed messages cannot revive it.

Final roster choice uses bounded majority ballot recovery. A proposer sends `Prepare` and gathers `Promise` from a strict majority of the parent. Each member records its highest promise and optional last accepted value until that parent commits. The proposer must select the successor from the highest accepted ballot reported by that quorum; only when none reports an accepted value may it select its new fully proved mutation. A member signs one vote per ballot only at or above its promise and only after validating the complete admission, clean-leave, or departure proof. It may accept a different value at a higher ballot only through this promise rule. A certificate is chosen by matching votes from a strict majority, and quorum intersection prevents two successors from being chosen. Prepare, promise, and accepted-value transitions are idempotent under duplicate or reordered delivery.

For admission, both endpoints first sign every `EdgeReady`, then the newcomer signs `JoinAuthorise`; only then may a parent start final Prepare or sign a successor vote. The first parent successor vote is the point of no return. Before it, failure expires and rolls the admission back. Afterwards, any member may recover the ballot and finish that same accepted successor even if the original proposer or newcomer disappears; the committed but unreachable member then follows ordinary pair/member recovery. For a one-to-two admission, loss of the newcomer after this point can therefore leave the sole parent safely roster-frozen: it cannot distinguish loss from a two-way partition and cannot form a strict majority. This avoids both split commits and permanent locks from partial final voting.

Every process applies and exposes a successor only after validating its portable certificate; duplicate delivery is idempotent and media remains blocked until local validation. Clean leave and unexpected departure use the same prepare/promise recovery. Concurrent clean leaves may choose one successor or none before shutdown, but cannot create siblings. Phase 2 guarantees safety, not liveness, for simultaneous clean leaves; Phase 3 may recover a chosen clean successor or, after grace, propose an unchosen leaver as unreachable.

Signatures are verified before names, proposals, forwarded votes, pair grants, or successors affect state. A forwarded object retains its original author and signature. Decoders reject unknown types, non-canonical lengths or ordering, duplicates, invalid UTF-8, out-of-range seats/counts, trailing bytes, oversized frames, wrong rooms or parent digests, invalid signatures, insufficient certificates, and expired or superseded ballots before application.

### Stable v2 member invitations

The group invitation is a new v2 capability with this exact payload: version byte `0x02`, 16-byte room identifier, 32-byte issuer verifying key, endpoint count, `N` IPv4-and-port endpoint records, and a 32-byte invitation secret. Endpoint count remains `1..=16`; endpoints use the current usable-address rules and strict sorted/deduplicated canonical order. The decoded payload is `88..=178` bytes and the unpadded Base64url `resonance://join/` URI is at most 255 ASCII bytes. Parsers reject padding, non-canonical Base64url, wrong shape, zero ports, duplicate/unsorted endpoints, disallowed addresses, trailing bytes, and unknown versions.

The invitation remains owner-only when written to a file and redacted from diagnostics. HKDF-SHA-256 uses salt `resonance/group-invitation/v2`, the 32-byte invitation secret, and the exact ASCII info labels `context`, `bootstrap/issuer-to-joiner`, and `bootstrap/joiner-to-issuer` to derive respectively 16, 32, and 32 bytes.

Invitation bootstrap frames are `frame_len u32`, magic `RSG2`, message type `u8`, derived context `[u8; 16]`, join nonce `[u8; 32]`, issuer challenge `[u8; 32]`, payload length `u32`, payload, and HMAC-SHA-256 tag `[u8; 32]`. `frame_len` is everything after itself; payload is at most 32,768 bytes. The tag covers `resonance/group-bootstrap/v2\0` followed by bytes from magic through payload, using the directional key implied by the message type, and is verified before payload parsing.

The issuer first sends zero-payload `Challenge=0x01` with zero nonce and a fresh non-zero challenge. `JoinHello=0x02` is joiner-to-issuer with that challenge, a fresh non-zero nonce, and payload `newcomer key, length-prefixed canonical signed Profile, signature`. The Profile must use that author key, room ID, sequence zero, and a valid display name. `Ready=0x03` is issuer-to-joiner with the same nonce/challenge and payload `admission ID, seat, length-prefixed canonical signed issuer PairGrant, length-prefixed canonical signed issuer Profile`. `Offer=0x04` and `Answer=0x05` follow in their respective directions with matching nonce/challenge and non-empty SDP. Terminal issuer responses are zero-payload `Busy=0x06` and `Full=0x07`, or `Reject=0x08` with exactly one reason byte: malformed SDP `1`, unsupported SDP `2`, local setup `3`, admission rejected `4`, or expired `5`. After a valid `JoinHello`, every terminal echoes that attempt’s nonce and challenge; terminals with zero or mismatched values are rejected. Before a valid Hello, malformed input closes silently rather than producing a reusable terminal.

The `JoinHello` signature input is `resonance/group-join/v2\0`, room ID, issuer key, derived context, challenge, nonce, newcomer key, and the signed Profile’s object digest. A challenge is valid only on the TCP connection which created it and expires with the 10-second attempt, so replayed Hello bytes cannot create a reservation on a new connection. Exact duplicate frames within one state are idempotent; changed nonce/challenge bytes are rejected. `Ready` is sent only after the matching reservation exists. Its signed PairGrant and the nonce/challenge bind the subsequent offer/answer and provisional issuer edge to that admission. A bad `JoinHello` is rejected before reservation; any later shape, direction, room, issuer, context, HMAC, nonce, challenge, key-signature, grant, or replay error prevents engine creation and rolls the reservation back.

Every committed member may own one invitation while remaining in the room. Repeated mint actions return its exact cached text. The invitation may admit sequential holders, reports full while all six seats are committed or reserved, works again after a committed vacancy, and stops working when its issuer leaves. The room does not migrate or republish another member’s invitation.

A v2-capable group frontend rejects v1 capabilities as unsupported. During Phase 1 only, the existing pair TUI may temporarily retain v1 while the new headless group path proves v2; Phase 2 removes that transitional path rather than maintaining long-term compatibility.

### One-use pair introductions

A user invitation authenticates only the newcomer’s first provisional edge to its issuer. Once the room reserves a seat, each existing member signs one expiring, one-use PairGrant for its own direct edge. The exact grant fields are in the control-object table above; it binds the join transcript and its complete `RGC1` frame is at most 372 bytes. A grant contains no shared secret. The issuer’s grant travels in `RSG2 Ready`; other members’ signed grants are forwarded to the newcomer over that first encrypted reliable pair-control channel. Forwarding reveals no bearer credential and cannot let the issuer impersonate either endpoint.

Every non-issuer edge uses a 36-byte unauthenticated selector, magic `RSP1` plus PairGrant digest, followed by signed frames: `frame_len u32`, magic `RSP1`, type `u8`, room ID, admission ID, PairGrant digest, nonce `[u8; 32]`, challenge `[u8; 32]`, payload length `u32`, payload, author key, and Ed25519 signature. The selector can only request a challenge for a currently live local grant; it reserves no state. Payload is at most 32,768 bytes. The signature input is `resonance/pair-bootstrap/v1\0` followed by bytes from magic through author key. The fixed header is length-checked, the author must equal the grant’s expected endpoint for that direction, and the signature is verified before SDP parsing.

The member answers a valid selector with member-signed `Challenge=0x01`, zero nonce, a fresh non-zero challenge, and empty payload. The newcomer sends `Hello=0x02` with a fresh non-zero nonce, that challenge, and empty payload; the member sends empty `Ready=0x03`; then newcomer `Offer=0x04` and member `Answer=0x05` carry matching nonce/challenge and non-empty SDP. Member-signed `Reject=0x08` carries exactly one reason byte: malformed SDP `1`, unsupported SDP `2`, local setup `3`, or expired `5`. Before valid Hello it uses zero nonce and the connection’s challenge; afterwards it echoes both active values. A Reject from another connection or with mismatched values is rejected. A challenge is connection-bound. The member pins the first valid signed Hello, treats exact duplicates idempotently, rejects changed replays, and consumes the grant when DTLS becomes secure; a failed attempt may retry only on a new connection and challenge before the local reservation expires. The issuer edge uses the same nonce/challenge and SDP state rules inside its HMAC-authenticated `RSG2` exchange.

Byte-exact protocol tests pin both frame families, directions, sizes, signatures/HMACs, and state transitions. They replay authenticated terminal responses and challenges across connections and require rejection before the success-path process tests run.

The newcomer therefore establishes and validates one independent DTLS-SRTP edge with every member without a room-wide or forwarded pair secret. The invitation issuer coordinates only the join received through its link; it does not relay media or remain special after commit. Pair grants and provisional transport details never appear in the TUI, headless events, assertion messages, or ordinary diagnostics. A grant is invalid outside its exact admission, pair, parent roster, join transcript, and local lease. Failed, replayed, consumed, expired, or superseded grants cannot create another engine.

### Encrypted group control channel

Group SDP replaces the current pair protocol with one reliable ordered WebRTC data channel labelled `resonance-control` and negotiated as `resonance-control-v2`. A v2 engine rejects v1, extra, text, unordered, or unreliable channels. Each binary data-channel message contains exactly one complete canonical `RGC1` signed object or certificate of at most 16,384 bytes; empty, truncated, concatenated, oversized, or unknown frames fail that pair before readiness and degrade it afterwards.

Each pair has bounded inbound and outbound control queues of at most 64 messages and 1 MiB, whichever is reached first. Unsent Profile or Mute objects coalesce to the highest sequence per author. Roster objects and certificates never drop or coalesce: if stale coalescible state cannot make room, queue overflow or write backpressure lasting the existing three-second I/O bound aborts a provisional admission or marks an established pair degraded. Processing and forwarding preserve message boundaries, reject stale revisions before enqueueing, and forward each accepted signed object at most once per neighbouring pair. No control congestion blocks another pair or allocates an unbounded retry queue.

After DTLS and channel open, both endpoints exchange `PairHello`. Its author, room, parent roster, admission, member key, and seat must match the active PairGrant, while its Profile digest must match that endpoint’s supplied signed Profile; for the newcomer this also matches the Profile transitively bound by the join transcript. For committed recovery the all-zero admission marker instead binds the current roster. Pair transport is secure only after both hellos and both signed Profiles validate. A provisional pair may then produce `EdgeReady`, but its media remains blocked until the admission certificate commits. This replaces the v1 two-seat `InitialState`; Mute uses its signed v2 object.

A creator makes sequence-zero Profile when it creates the room. A newcomer supplies its sequence-zero Profile in `JoinHello`; the issuer forwards that exact object with `Reserve`, and a parent member will not accept the reservation until the Profile author, room, digest, sequence, and name validate. `RSG2 Ready` gives the newcomer the issuer Profile before the v2 data channel opens; the issuer already holds the newcomer Profile from `JoinHello`, so the first `PairHello` exchange cannot wait on itself. Once that issuer edge is secure, the issuer sends the newcomer the latest valid Profile held for every other parent member. Before signing `SuccessorVote`, every participant must hold one valid Profile for every successor member, and the certificate carries one such bounded snapshot for cold validation. A validator never replaces a locally held higher sequence with the snapshot; higher-sequence Profile updates received before or after commit replace older displayed state. This gives every provisional row and each local `member_joined` event an authenticated name without putting names in roster identity.

### Atomic full-mesh admission

Joining is asynchronous and provisional:

1. The invitation issuer authenticates the holder and receives its fresh member identifier and display name.
2. The issuer proposes the lowest vacant seat against one exact roster revision.
3. Every committed member in the connected room control graph reserves that same admission and seat. A member does not reserve two competing admissions in one round.
4. Every existing member supplies a one-use pair grant; the newcomer establishes and validates all required pair edges.
5. The newcomer authorises the exact successor; a strict majority of the parent roster then chooses it through the recoverable ballot.
6. The newcomer is announced, its media becomes admissible, and its inbound lane becomes audible after the commit.

Before commit, the reserved roster row is visibly provisional rather than a committed member. As each local direct edge becomes authenticated, that endpoint shows the newcomer’s self-asserted pending name, reserved seat, authenticated network address, connection state, and explicit `media blocked` status. Headless mode emits the corresponding provisional-edge event. This satisfies the no-unannounced-connections rule without implying room membership. No provisional capture reaches the room and no existing capture reaches the newcomer. Before the first parent successor vote, any grant failure, pair failure, validation mismatch, rejection, or deadline aborts the whole admission, removes every provisional display/event state, tears down all provisional edges, and releases the seat while leaving the user invitation reusable. After that point of no return, peers finish the chosen commit; a member already unreachable when the certificate arrives enters normal recovery rather than being rolled back.

The seventh member receives a terminal room-full result. A provisional reservation counts towards the six-seat limit. Invalid or unauthenticated attempts create neither a visible member nor a reservation.

### Leaderless roster progression

No permanent member is the room coordinator. The invitation issuer proposes only the admission initiated through its own link. All committed members validate the signed parent roster, seat choice, member key, pair set, and successor before signing it.

The authenticated reservation, prepare, promise, accepted-value recovery, edge-ready, and certificate rules above serialize concurrent proposals without a permanent authority. A losing issuer retries automatically after deterministic staggered backoff. If another admission committed first, it rebases onto that successor or reports room-full. Delayed lower ballots and incomplete certificates cannot commit.

Ordinary admission requires every currently committed member’s signed acceptance and a direct newcomer edge to each. Signed group-control objects may be forwarded across authenticated pair channels when one established media edge is degraded, so a connected control graph can continue making progress. The room assumes admitted members deliver valid signed control they accept; availability against a Byzantine member is out of scope.

Every roster commit names one exact parent revision and digest. Stale, duplicate, conflicting, skipped, incorrectly signed, or insufficient-quorum successors are rejected without changing seats or media admission.

### Pair transport and capture fan-out

The room remains a full mesh of independent WebRTC pair connections: three members form three edges; six form fifteen. Every process sees at most five pair engines. Each edge preserves the existing approved SDP profile, authenticated bootstrap, DTLS-SRTP, one-packet RTP reordering, reliable ordered control, source-address routing, secret redaction, and bounded shutdown.

Offerer/answerer remains a transport fact only. Membership supplies the expected local and remote member identifiers and seats. Secure pair readiness requires both endpoints to validate that exact room state before media admission. Inbound direction derives from `relative_azimuth(local_seat, remote_seat)`, not bootstrap role.

The local processed capture stream enters the group module once. Each canonical 48 kHz Opus frame is encoded once and fanned out to every committed secure pair, while each pair retains independent RTP/SRTP sequence, route, congestion, error, and shutdown state. Local mute clears shared encoder staging, sends no stale pre-mute audio after unmute, and propagates ordered mute state to every current and later pair.

One pair’s queue pressure, engine failure, retry, or shutdown cannot block capture delivery to another pair. Per-peer and aggregate overflow counters remain observable.

### Independent peer lanes and protected group mix

The final live playback adapter owns five fixed remote-member slots. Phase 1 instantiates only the two slots its exact three-member capacity can address; Phase 2 widens that fixed array and bounded callback loop to five alongside six-member admission. Both phases use the final fixed `1/√5` headroom, so widening capacity does not change existing call level. Each slot has its own SPSC lane, prebuffer state, reset generation, underrun accounting, member binding, and gain. A pair renderer continues to decode, resample, and produce the existing dry/centred/spatial quintet, but writes only to its assigned slot. Resetting or replacing one pair clears only that slot.

The realtime output callback performs bounded work over the five slots without locking or allocation. For each device frame it substitutes silence for a buffering, disconnected, or empty slot; applies that listener’s local per-peer gain identically to all five lane values; sums the active dry, centred-left/right, and spatial-left/right values; then applies one fixed `1/√5` group-headroom factor.

One shared peak-protection envelope observes the maximum absolute sample across all five summed lane values and applies the same gain to dry, centred, and spatial output. It has immediate protection, bounded release, a `-1 dBFS` ceiling, and no lookahead or added playout delay. Fixed headroom should make it an occasional safety net rather than ordinary compression. It never gates, prioritises, or independently ducks a voice or render mode.

The existing render-mode selector and click-free crossfade operate on the protected complete mix. A mode change therefore keeps the same members, per-peer gains, headroom, limiter history, network path, codec, and timing; placement remains the intended variable.

Per-peer receive gain is session-local, keyed by member identifier, and retained across pair retries. It supports muted, then `-24 dB` through `+12 dB` in `1 dB` steps, defaults to `0 dB`, and returns to `0 dB` for a new member who later occupies the same seat. Automatic loudness matching remains deferred.

### Pair recovery, departure, and partitions

An established pair failure affects only that pair. Its two endpoints render silence for each other, show the edge as degraded, and retry fresh pair transport state while all other media continues. A persistent broken pair does not evict either endpoint. If every committed member remains reachable through the authenticated control graph, roster changes may continue; a newcomer still has to form a direct edge to every committed member before admission.

A member which becomes unreachable from every member in a connected component keeps its seat for a 30-second reconnect window. Pair recovery continues during that window and admissions which would depend on the unreachable member wait. A successful retry restores the same member and seat without a roster revision.

After the window, only a departure certificate signed by a strict majority of the previous committed roster may remove the unreachable member. A one-member remainder of a two-member roster cannot do so, including when the missing member disappeared immediately after admission’s point of no return; it keeps audio/device state but blocks invitations and roster changes until that same member reconnects or the user explicitly leaves for a new room. Quorum intersection and highest-accepted-value recovery prevent two network partitions from advancing different roster histories. A majority component may continue after committing unreachable minority members; a minority component keeps its existing audio but freezes admission and departure changes. An even split also freezes. When connectivity returns, a component validates any majority certificate chained from its last roster; removed members return to idle and must join again with new identities.

A clean authenticated leave skips the reconnect window and proposes the exact successor which removes itself. The leaver sends its parent-bound intent, runs Prepare, signs only the value allowed by the returned promises, and waits within the one-second shutdown bound for the certificate. Receipt confirms removal; timeout still closes locally. A complete existing vote set may finish after exit, but stale intent cannot be rebased; otherwise peers use ordinary unexpected-loss recovery. The explicit TUI Leave action then closes that member’s invitation and pair edges, clears its local room state, and returns to idle while keeping audio devices and local settings active. `q`, Ctrl+C, Ctrl+D, SIGINT, SIGTERM, and terminal-loop errors attempt the same path before process exit. A second termination signal may force exit; SIGKILL, crashes, and power loss use the recovery rule.

There is no automatic room merge. Users trapped in a minority without quorum can leave and create or join a fresh room.

### Names, roster, and controls

A display name is `1..=32` UTF-8 bytes after trimming outer ASCII whitespace. It must contain no Unicode control character; empty, overlong, invalid, or control-bearing edits are rejected atomically. Names need not be unique. The TUI derives its initial self-asserted name from the OS account environment by applying the same rule and falls back to `anonymous` when the value is absent or invalid. Settings allow editing it before or during a room; an in-room change is a signed member-owned update. Headless mode accepts the same bounded name explicitly for deterministic tests and automation.

The Participants panel remains a compact six-row roster ordered by canonical seat number. Each occupied row shows its seat number, listener-relative position glyph, display name, mute state, connection state, and receive gain. Empty seats remain visible. The relative glyphs are:

| Position | Glyph |
| --- | --- |
| self | `⬇` |
| ahead | `⬆` |
| forward left / right | `⬉` / `⬈` |
| hard left / right | `⬋` / `⬊` |

Keyboard navigation highlights a remote row. Number keys `1`–`6` directly select canonical seats `0`–`5`; the local row may be selected for inspection but not receive-gain adjustment. `-` and `+` change the selected remote gain, and `0` restores `0 dB`. These shortcuts are inert while a text or modal editor has focus. The selected row exposes authenticated address and detailed connection state without treating the address as human identity.

`[l]` is available to every committed member and shows or recopies that member’s stable invitation. `[j]` is available only while idle; changing rooms requires Leave first. The Controls and Participants views distinguish idle, listening, joining, reserving, forming pair edges, connected member count, room full, degraded edges, reconnect grace, majority-active partition, minority-frozen partition, and visible admission failure without exposing secrets.

### Headless group frontend and events

The final device-free grammar is:

```text
resonance --headless --name NAME --source FILE [--sink FILE] [--events FILE]
  [--wait-for-members N] (--mint-link FILE | --join-link FILE)
  [--publish-link FILE]
```

`--name` follows the display-name rule. `--wait-for-members` defaults to `2` and accepts `1..=3` in Phase 1, then `1..=6` when Phase 2 lifts room capacity; a value above the current phase capacity is rejected during argument parsing rather than waiting forever. Source pacing starts once the local membership is committed and total committed count first reaches that value, then never pauses for later churn. `--mint-link` creates a room and publishes the creator’s stable invitation. `--join-link` consumes an invitation. From Phase 2, `--publish-link` is valid with `--join-link` and publishes that joined member’s own invitation after commit; it conflicts with `--mint-link`. Each process writes the locally rendered complete stereo group mix and exits through clean Leave after source EOF and the bounded playout drain.

Every event remains one flat JSON object with `event` first and integer `t` milliseconds. Member identifiers are full 43-character Base64url verifying keys. The maintained event families and required fields are:

| Event | Required fields |
| --- | --- |
| `invitation_minted` | none beyond `event`, `t` |
| `seat_assigned` | local `member`, `seat` |
| `admission_pending` | 22-character Base64url `admission`, pending `member`, `seat`, `name` |
| `provisional_connected` | `admission`, pending `member`, `seat`, authenticated `address`, `media_blocked:true` |
| `admission_finished` | `admission`, `seat`, `outcome` of `committed` or `aborted`, and for abort one of `busy`, `full`, `edge_failed`, `timed_out`, `stale`, `superseded`, `rejected`, `shutdown` |
| `member_joined` | remote `member`, `seat`, `name` |
| `member_updated` | `member`, current `name`, `muted` |
| `pair_state` | `member`, one of `secure`, `degraded`, `recovering` |
| `member_left` | `member`, `seat`, one of `clean`, `unreachable`, `partition_commit` |
| `partition_state` | one of `complete`, `majority`, `minority`, `even` |
| `stats` | existing aggregate counters plus a bounded `member`-keyed record per current remote member |

Admission identifiers are random 16-byte values encoded as 22-character unpadded Base64url. Every process which emits `admission_pending` emits exactly one matching `admission_finished`; committed local identity uses `seat_assigned`, while `member_joined` is emitted exactly once for each remote member when that member first appears in the local committed roster. A newcomer therefore emits `seat_assigned` for itself and `member_joined` for every existing member; existing members emit `member_joined` for the newcomer. Names and addresses are correctly JSON-escaped. Events, diagnostics, assertion messages, and retained failure output exclude complete invitations, invitation secrets, pair grants, pair secrets, SDP, signatures, and raw control frames.

The three-process oracle uses overlapping deterministic sources with `--wait-for-members 3`. A test-side bounded v2 bootstrap client can authenticate and hold one admission before its final pair edge, proving provisional events and all-silent sinks before commit without adding a product fault flag. The completed scenario proves seats `0`, `1`, and `2`; all three direct pair edges; both remote tones in every sink; listener-relative channel energy for lateral seats; exact source-tail handling; bounded clean exit; invitation cleanup; and secret redaction.

The six-process oracle generalises tone presence and seat direction across all thirty directed listener/source relationships without making absolute realtime performance claims. The isolated-host topology layer may reuse the current built image and private Docker network.

Phase 3 adds only the controlled connectivity cuts needed by its lifecycle contract: scoped firewall drop rules partition named peer pairs or components on the private Docker bridge, then remove those rules to test healing. This is not a general degraded-network suite and makes no loss, jitter, latency, or soak claim; those remain deferred. Docker/`NET_ADMIN` absence fails that explicit Phase 3 scenario rather than skipping it.

## Key decisions & tradeoffs

- Use one deep group-call module with private pair-transport and realtime-playout ports; reject a caller-visible edge supervisor, one giant mesh worker interface, and an `apply(Action)` façade.
- Replace app-level `DirectSession` rather than layering a group above its one-role, one-worker, two-seat policy.
- Keep one DTLS-SRTP connection per member pair; reject an audio hub, SFU, or member relay so every media path stays directly E2EE.
- Use one-use pair introductions from each existing member; reject one room-wide pair credential and a permanent admission coordinator.
- Commit newcomers atomically after every required direct edge; reject partial membership and half-audible rooms.
- Keep user invitations stable and reusable until their issuer leaves; reject one-use user invitations and invitation migration.
- Assign the lowest vacant seat and never move existing members; reject minter-selected or longest-vacant allocation.
- Use ephemeral member signing keys, signed canonical roster objects, and leaderless bounded ballots with automatic retry; reject hop-identity as origin authentication, manual retry, and permanent authority for concurrent admissions.
- Require every member to reserve an admission and prove its direct edge, then choose the fully proved successor by recoverable strict-majority ballot; use the same quorum safety for departures after the 30-second grace.
- Let a connected but degraded room continue and admit when every member can still vote; reject indefinite admission blocking on an unrelated broken pair.
- Encode local Opus once and fan out the payload; accept independent per-pair RTP/SRTP state rather than repeated resampling and encoding.
- Mix fixed independent peer lanes in the realtime playout adapter; reject multiple producers writing one ring and any peer reset which clears other audio.
- Use fixed five-peer headroom and one shared mode-independent limiter; reject participant-count gain changes, hard clipping, adaptive levelling, gating, and ducking.
- Ship manual listener-local per-peer gain now; defer automatic microphone and loudness matching until real-session evidence justifies it.
- Use a compact arrow-annotated roster; reject a space-hungry hexagon diagram and responsive dual presentation.
- Derive an editable self-asserted name from the OS account; reject account identity and mandatory startup interaction.
- Add explicit Leave and bounded signal-aware shutdown; reject quit-only room departure.
- Introduce v2 group invitations and retire v1 after migration; reject maintaining two application session models indefinitely.

## Risks / unknowns

- Signed leaderless roster progression is the highest correctness risk. Canonical encoding, ballot promises, supersession, reservation expiry, edge attestations, commit certificates, and quorum rules need deterministic model tests under duplication, delay, reordering, split votes, proposer loss, accepter loss, stale recovery, and partitions before process E2Es are trusted.
- Ed25519 keys authenticate a room member’s control authorship but not a human identity. The non-Byzantine availability model means an admitted malicious member can still withhold reservation acceptance, pair setup, or forwarding and stall admission; preventing that would require a materially different consensus and moderation design.
- Six members create fifteen pair connections and five engines, outbound routes, inbound decoders, resamplers, and convolvers per process. CPU, timer fairness, memory, and realtime stability are unmeasured on target hardware.
- A six-process Docker functional test can prove topology and media presence, but VM scheduling makes strict underrun and latency claims unreliable. Performance needs separate native measurement and soak.
- Fixed `1/√5` headroom makes one-to-one calls about 7 dB quieter than the current pair path. This is intentional stability; manual per-peer gain and ordinary device volume compensate, while real sessions may show the calibration needs revisiting.
- A no-lookahead limiter can alter rare transients. Shared mode-independent gain prevents it confounding the spatial toggle, but listening acceptance remains required.
- Per-peer gain up to `+12 dB` can make limiting common for a badly calibrated source and amplify noise; the control is manual and visible rather than automatic.
- Generic BRIRs and the arrow roster may not match every listener’s perceived direction. This remains an experimental risk, not a networking defect.
- The selected Unicode arrows can render with inconsistent width or glyph support across terminals; constrained snapshot and manual terminal checks must retain readable fallback spacing.
- Host-only IPv4 means one failed pair aborts a new member even when every other pair is reachable. This is an accepted limitation until the real-networks rung.
- Majority departure after a partition deliberately chooses one surviving room history. Removed minority members must rejoin. A two-member unclean split, including an immediately lost newly committed member, cannot make membership progress without an explicit fresh room; this is the safe result under the settled no-witness, no-coordinator constraint, and clean Leave remains the path which preserves a singleton session.
- Environment-derived names can expose an unwanted local account name. The value is visible before sharing and editable; no persistence or verification is claimed.
- Phase 1 temporarily carries v1 pair TUI and v2 headless group behaviour in one binary. Phase 2 must remove that migration state rather than normalise it.

## Dependencies

- Product constraints and security posture: `docs/vision.md` and `docs/decisions.md`.
- Current secure pair transport and its two delivery phases: `docs/2026-07-24_secure-direct-link-webrtc/spec.md`.
- Transport, full-mesh, and pair-introduction findings: `docs/research/2026-07-24_encrypted-transport-and-join-links.md`.
- Multi-peer headless and container feasibility: `docs/research/2026-07-20_containerised-network-testing.md`.
- Active outside-in verification contracts: `docs/testing.md`, `tests/direct_link_e2e.rs`, and `tests/isolated_direct_link_e2e.rs`.
- Existing `str0m`, reference Opus, BRIR, convolution, resampling, ring-buffer, Ratatui, Crossterm, Tokio, SHA-256, HMAC/HKDF, and randomness dependencies.
- An Ed25519 implementation for ephemeral room-control signatures. Its crate and exact API are selected in the Phase 1 plan, then added with `cargo add` and verified against resolved source; the protocol contract is 32-byte verifying keys and 64-byte signatures.

## Phase outline

The Goals describe the final Phase 3 contract. Each phase is one PR and the smallest outside-in widening which can prove its new behaviour; tasks inside a phase may refactor under that working slice but may not land disconnected protocol or audio scaffolding.

| Contract | Phase 1 | Phase 2 | Phase 3 |
| --- | --- | --- | --- |
| Committed capacity | Exactly 3 | Up to 6; seventh rejected | Up to 6 under churn |
| Group frontend | Headless v2; pair TUI temporarily remains v1 | Headless and TUI both v2; v1 removed | Same |
| User invitation issuer | Room creator only | Any committed member | Any committed member concurrently |
| Invitation lifetime | Stable, reusable, issuer-owned | Same | Same across recovery; dies on committed issuer departure |
| Admission | One sequential proposal; unanimous reservation and recoverable majority commit | Sequential proposals; connected stable roster | Conflicting proposals automatically serialize and rebase |
| Departure/recovery | Clean headless EOF only; unexpected loss ends the scenario | Explicit clean Leave and bounded app shutdown; unexpected loss is visibly degraded and blocks roster changes | Independent pair retry, connected-degraded progress, 30-second grace, majority departure, minority freeze/reconciliation |
| Media | Three-member triangle, two remote lanes | Five remote lanes, manual gain, six-member mix | Same through pair recovery and churn |
| Outside proof | Three-process native E2E plus focused protocol/mixer tests | Six-process functional E2E, TUI snapshots, v1 retirement audit | Docker firewall-cut churn, minter-leave, concurrent-join, degraded-edge, partition, healing, and safe two-member freeze scenarios |

1. **Three-person secure headless mesh** — Add signed room identity and sequential roster commit, the bounded v2 creator invitation, one-use pair introductions, three pairwise WebRTC edges, independent peer lanes, fixed protected group mixing, the exact group headless/event contract, and a three-process oracle. These behaviours are inseparable in the first useful proof: without any one of them, no process can admit and audibly mix two authenticated remote members through the supported frontend.
2. **Six-person TUI room** — Replace the pair TUI with the group-call seam, lift admission and playout to six, add editable self-asserted names, the arrow roster, participant selection and manual gain, any-member sequential stable invitations, explicit Leave, signal-aware shutdown, six-process verification, and the v1 retirement audit. This is the first user-operable group room; Phase 1’s headless-only path remains supported rather than being replaced.
3. **Decentralised lifecycle under churn** — Add simultaneous invitation proposals, bounded ballot supersession and automatic retry, independent pair recovery, connected-but-degraded admission, 30-second member grace, strict-majority departure certificates, minority freeze and reconciliation, vacancy reuse, and the final minter-departure guarantees. Deterministically cut a newcomer immediately after the one-to-two admission point of no return and prove the surviving singleton freezes without admitting or forking. Close the delivered TODO items and add deterministic model plus outside-in churn/partition evidence.
