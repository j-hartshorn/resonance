# Resonance - Vision

A terminal application that lets a small group of people talk as if they were sitting in the same room.

## The problem

Voice chat today - Zoom, Discord, Meet - flattens conversation. Every voice arrives from the same point in the centre of your head, aggressive processing strips the life out of it, and the whole pipeline is built around the assumption that one person speaks at a time. Overlap becomes noise, so people wait their turn, and the natural rhythm of group conversation - interjections, side comments, two people briefly talking over each other and yielding - dies.

## The hypothesis

If audio is high-fidelity, low-latency, and spatially placed - each participant occupying a distinct, *stable* position in a virtual room - then overlapping speech stays **separable**: you can follow one voice through the overlap, or switch attention between speakers, the way you can around a dinner table. Nobody claims six simultaneous sentences become comprehensible; the claim is that overlap stops being a collision and starts being a conversation.

That single property should make remote conversation feel dramatically more natural. It is a hypothesis, not a foregone conclusion - and this project exists to test it.

## Who it's for

Concentric circles, honestly stated:

1. **Me.** A personal tool first; it has to be something I actually want to live in.
2. **My circles.** Technically comfortable friends and teammates - people happy to install a terminal app, wear wired headphones, and receive a join link over a channel we already trust.
3. **Maybe wider, post-proof.** If the hypothesis holds, reducing friction for broader audiences (teams on corporate networks, non-technical friends) becomes a question worth asking. It is not a present claim.

## Pillars

The properties the product is not allowed to lose:

1. **Stable spatial presence.** Up to six participants occupy fixed seats around a virtual hexagon, facing inward. Seats are sticky: a voice never moves during a session - leavers leave an empty chair, joiners take one. Relative geometry is consistent for everyone: if A hears B to their left, B hears A to their right. Your brain should track who's speaking by where they are, and the map must never break under churn.
2. **Hi-fi audio.** Full-band voice, minimal processing damage - polish, never transformation. As good as is practical over a decent internet connection.
3. **Overlap survives.** No speaker-priority gating or ducking, ever. Overlapping voices are preserved and kept separable, with transparent gain management - loudness calibration, headroom, limiting - so five simultaneous voices stay balanced instead of clipping.
4. **End-to-end encrypted, peer-to-peer preferred.** Audio is always end-to-end encrypted. Direct peer-to-peer with no managed servers is the strong preference and current design - but it is subordinate to people actually getting into the room. If serverless joining proves to block real users, we relax it (an E2EE-compatible relay is the named escape hatch).
5. **Ephemeral by default.** No accounts. Create a session, share a temporary link, people join. The session survives any individual leaving, including its creator.
6. **Low latency.** A first-class constraint, but not an absolute one - when it conflicts with another pillar we weigh the tradeoff case by case.

## The experiment

The hypothesis gets tested deliberately, not vibed:

- **The toggle.** A centred, non-spatial rendering mode on the *identical* pipeline - same codec, same processing, same latency, same network path. One keystroke flips it mid-call, so spatial placement is the only variable that changes.
- **The checklist.** During real sessions, deliberately observe: can listeners tell who's speaking without looking? When voices overlap, can you follow one or does it collapse? What is the measured mouth-to-ear latency? After an hour, are people more or less tired than in a centred call?
- **The staged path.** The audio experiment is never gated on the networking system:
  1. *Perceptual test* - spatialised overlapping voices, local machine, no network.
  2. *Live LAN test* - five or six real people, real mics, toggle flipping, trivial connectivity.
  3. *Real networks* - the tiered joining flow, measured edge-by-edge.

**Success:** in spatial mode, listeners identify speakers by position and follow speech through overlap noticeably better than in centred mode, and hour-long sessions feel less fatiguing - consistently, across multiple real conversations.

**Kill criterion:** if fair repeated trials show no felt difference between spatial and centred on the same pipeline, the hypothesis is dead. What remains is a nice hi-fi voice tool, and whether that alone justifies the project is a separate, honest decision.

## Scope

### In

- Live group voice with the pillars above, up to six people.
- Six sticky hexagon seats, assigned on join.
- The centred/spatial toggle and experiment checklist.
- Per-user controls: self-mute, individual volume adjustment, audio device selection.
- Opt-in echo cancellation toggle for participants on speakers.
- macOS first. Written in Rust with an eye to cross-platform later, but we don't block on it.

### Later (post-proof, roughly in order)

- **Shared system audio** - music into the room as an ambient, non-spatialised stereo backdrop with per-listener volume. Firmly a nice-to-have; first candidate once the hypothesis passes.
- User-controlled movement around the virtual room.
- Automatic echo detection that prompts the offending participant.
- An E2EE-compatible relay for peer pairs that cannot connect directly.
- Persistent rooms via DHT session naming. The DHT provides *discovery only* - reachability, identity, and empty-room persistence remain separate problems to solve at the time.
- Other platforms.

### Out

- Text chat.
- Recording.
- Video, screen sharing.
- Large calls, broadcast, webinar anything.
- Accounts, contact lists, presence - any social layer.
- Connecting peer pairs whose networks cannot form a direct route (accepted limitation; fails visibly).

## Operating envelope

The experiment's claims only hold inside it:

- **Wired headphones and a known-good microphone.** Bluetooth playback adds latency, and a Bluetooth headset mic silently degrades the link to a low-quality profile - either invalidates the fidelity and latency measurements. The app allows free device selection; testers bear the envelope in mind.
- Headphones are assumed throughout: they usually make the echo path negligible enough to omit echo cancellation from the default pipeline, which is where much of the fidelity comes from. AEC exists as a per-user toggle for anyone outside the envelope.
- A decent home or office internet connection. Fullband voice to five peers is ~640 kbps upload - comfortable, but not guaranteed on hostile networks.

## Honest security posture

- The join link is the credential: possession admits you, and the end-to-end encryption is authenticated against it. A leaked link means starting a new session.
- Every connection is announced in the TUI - *no unannounced connections*. Names, however, are self-asserted; there is no identity verification.
- There is no removal mechanism; ejecting someone means rotating to a new session.
- Peers connect directly, so every participant can see every other participant's network address. That is inherent to P2P and stated plainly.

## Risks

- **The hypothesis itself.** Spatial separation might not change conversation as much as hoped - which is exactly what the toggle exists to find out.
- **Generic HRTF variability.** Spatialisation through a generic head model works differently for different listeners; some may localise poorly. Room acoustics can reduce intelligibility rather than aid it.
- **Unconnectable pairs.** Some network combinations cannot form a direct route; accepted and visible, but it caps who can use it together.
- **Mix balance.** Calibration and limiting across wildly different microphones is easy to get subtly wrong, and it directly undermines pillar 3 if so.
- **Join friction.** How often real NATs force the manual paste-back fallback is unknown; if it's "usually", joining feels clunky and we revisit the serverless preference.
- **Platform friction.** macOS permissions, installation, and audio-device quirks all sit between a curious friend and their first session.

Settled design decisions and their rationale live in [decisions.md](decisions.md).
