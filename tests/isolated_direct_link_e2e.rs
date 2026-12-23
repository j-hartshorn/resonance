use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use std::f32::consts::TAU;
use std::fs;
use std::io::{self, Read};
use std::net::Ipv4Addr;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle, sleep};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[path = "isolated_direct_link/homes.rs"]
mod homes;

const CAPABILITY_PREFIX: &str = "resonance://join/";
const IMAGE: &str = "resonance-isolated-direct-link-e2e";
const RATE: u32 = 48_000;
const AUDIBLE_FLOOR: f32 = 1.0e-6;
const SOURCE_SECS: usize = 5;
const OUTAGE_SOURCE_SECS: usize = 12;
const BEFORE_OUTAGE: Duration = Duration::from_secs(2);
const OUTAGE: Duration = Duration::from_secs(3);
const RECOVERED_TAIL_SECS: usize = 3;
const UNEVEN_NETWORK: &str = "tc qdisc add dev eth0 root netem delay 40ms 15ms loss 5%";
const MOST_DROPOUTS: f32 = 0.02;
const BUILD_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const DOCKER_TIMEOUT: Duration = Duration::from_secs(30);
const CALL_OVERHEAD: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

#[test]
fn valid_capability_with_wrong_minter_ip_is_rejected() {
    let capability = capability_uri(&[[172, 18, 0, 2]], [7; 32]);

    assert!(!capability_contains_minter_ip(&capability, Ipv4Addr::new(172, 18, 0, 3)).unwrap());
}

fn capability_contains_minter_ip(
    uri: &str,
    minter_ip: Ipv4Addr,
) -> Result<bool, InvalidCapability> {
    let encoded = uri
        .strip_prefix(CAPABILITY_PREFIX)
        .ok_or(InvalidCapability)?;
    let payload = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| InvalidCapability)?;
    if URL_SAFE_NO_PAD.encode(&payload) != encoded
        || payload.first() != Some(&2)
        || payload.len() < 2
    {
        return Err(InvalidCapability);
    }

    let endpoint_count = usize::from(payload[1]);
    let media = payload
        .get(2 + endpoint_count * 6..)
        .filter(|media| media.len() >= 2)
        .ok_or(InvalidCapability)?;
    let candidate_count = usize::from(media[0]) + usize::from(media[1]);
    if !(1..=16).contains(&endpoint_count) || media.len() != 2 + candidate_count * 6 + 32 + 32 {
        return Err(InvalidCapability);
    }

    Ok(payload[2..2 + endpoint_count * 6]
        .as_chunks::<6>()
        .0
        .iter()
        .any(|endpoint| {
            Ipv4Addr::new(endpoint[0], endpoint[1], endpoint[2], endpoint[3]) == minter_ip
        }))
}

#[derive(Debug)]
struct InvalidCapability;

impl std::fmt::Display for InvalidCapability {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("invalid capability")
    }
}

impl std::error::Error for InvalidCapability {}

#[test]
fn malformed_capability_errors_are_generic_and_secret_free() {
    let malformed = format!("{CAPABILITY_PREFIX}{}", URL_SAFE_NO_PAD.encode([1, 1]));
    let error =
        capability_contains_minter_ip(&malformed, Ipv4Addr::new(172, 18, 0, 2)).unwrap_err();

    assert_eq!(error.to_string(), "invalid capability");
    assert!(!format!("{error:?}").contains(&malformed));
    assert!(!error.to_string().contains(&malformed));
}

#[test]
fn container_addresses_must_be_distinct_and_non_loopback() {
    let minter = Ipv4Addr::new(172, 18, 0, 2);
    let joiner = Ipv4Addr::new(172, 18, 0, 3);

    assert!(validate_container_addresses(minter, joiner).is_ok());
    assert!(validate_container_addresses(minter, minter).is_err());
    assert!(validate_container_addresses(Ipv4Addr::LOCALHOST, joiner).is_err());
    assert!(validate_container_addresses(minter, Ipv4Addr::LOCALHOST).is_err());
}

fn validate_container_addresses(minter: Ipv4Addr, joiner: Ipv4Addr) -> Result<(), InvalidTopology> {
    if minter == joiner || minter.is_loopback() || joiner.is_loopback() {
        return Err(InvalidTopology);
    }
    Ok(())
}

#[derive(Debug)]
struct InvalidTopology;

impl std::fmt::Display for InvalidTopology {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("invalid container topology")
    }
}

impl std::error::Error for InvalidTopology {}

#[test]
fn failure_output_replaces_exact_capability_uri_and_payload() {
    let capability = capability_uri(&[[172, 18, 0, 2]], [8; 32]);
    let payload = capability.strip_prefix(CAPABILITY_PREFIX).unwrap();
    let output = format!("uri={capability} payload={payload}");
    let redacted = redact_capability(&output, &capability);

    assert!(!redacted.contains(&capability));
    assert!(!redacted.contains(payload));
    assert!(redacted.contains("<redacted capability>"));
}

fn redact_capability(output: &str, capability: &str) -> String {
    let output = output.replace(capability, "<redacted capability>");
    match capability.strip_prefix(CAPABILITY_PREFIX) {
        Some(payload) => output.replace(payload, "<redacted capability>"),
        None => output,
    }
}

#[test]
fn cleanup_rejects_foreign_resource_names() {
    let prefix = "resonance-isolated-direct-link-1-2-3";

    assert!(has_owned_prefix(
        prefix,
        "resonance-isolated-direct-link-1-2-3-minter"
    ));
    assert!(!has_owned_prefix(
        prefix,
        "resonance-isolated-direct-link-1-2-3foreign"
    ));
    assert!(!has_owned_prefix(prefix, "unrelated-minter"));
}

#[test]
fn cleanup_discovers_only_exact_existing_resource_names() {
    let owned = "resonance-isolated-direct-link-1-2-3-minter";

    assert!(is_exact_name_listed(
        &format!("unrelated-minter\n{owned}\n"),
        owned
    ));
    assert!(!is_exact_name_listed(
        &format!("{owned}-foreign\nunrelated-minter\n"),
        owned
    ));
}

fn has_owned_prefix(prefix: &str, name: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|suffix| suffix.starts_with('-'))
}

fn is_exact_name_listed(listing: &str, expected: &str) -> bool {
    listing.lines().any(|name| name == expected)
}

#[test]
fn cleanup_failure_fails_successful_scenario() {
    let result = finish_with_cleanup(
        Ok(()),
        [Err("temporary directory cleanup failed".to_owned())],
    );

    assert_eq!(result.unwrap_err(), "temporary directory cleanup failed");
}

#[test]
fn scenario_failure_is_preserved_with_every_cleanup_failure() {
    let result = finish_with_cleanup(
        Err("scenario failed".to_owned()),
        [
            Err("Docker container cleanup failed".to_owned()),
            Err("Docker network cleanup failed".to_owned()),
            Err("temporary directory cleanup failed".to_owned()),
        ],
    );

    assert_eq!(
        result.unwrap_err(),
        "scenario failed\nDocker container cleanup failed\nDocker network cleanup failed\ntemporary directory cleanup failed"
    );
}

fn finish_with_cleanup(
    outcome: Result<(), String>,
    cleanup_results: impl IntoIterator<Item = Result<(), String>>,
) -> Result<(), String> {
    let mut errors = outcome.err().into_iter().collect::<Vec<_>>();
    errors.extend(cleanup_results.into_iter().filter_map(Result::err));
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

#[test]
fn sink_requires_finite_non_silent_stereo_float_audio() {
    let dir = TempDir::new(&unique_prefix()).unwrap();
    let audible = dir.file("audible.wav");
    let silent = dir.file("silent.wav");
    let non_finite = dir.file("non-finite.wav");
    write_stereo_sink(&audible, &[1.0e-5, -1.0e-5]);
    write_stereo_sink(&silent, &[0.0, 0.0]);
    write_stereo_sink(&non_finite, &[f32::NAN, 0.0]);

    assert!(inspect_peer_audio(&audible).is_ok());
    assert!(inspect_peer_audio(&silent).is_err());
    assert!(inspect_peer_audio(&non_finite).is_err());
}

fn inspect_peer_audio(path: &Path) -> Result<(), InvalidSink> {
    let mut reader = hound::WavReader::open(path).map_err(|_| InvalidSink)?;
    let spec = reader.spec();
    if spec.channels != 2
        || spec.sample_rate != RATE
        || spec.bits_per_sample != 32
        || spec.sample_format != hound::SampleFormat::Float
    {
        return Err(InvalidSink);
    }

    let mut audible = false;
    for sample in reader.samples::<f32>() {
        let sample = sample.map_err(|_| InvalidSink)?;
        if !sample.is_finite() {
            return Err(InvalidSink);
        }
        audible |= sample.abs() > AUDIBLE_FLOOR;
    }
    audible.then_some(()).ok_or(InvalidSink)
}

#[derive(Debug)]
struct InvalidSink;

impl std::fmt::Display for InvalidSink {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("invalid peer audio")
    }
}

impl std::error::Error for InvalidSink {}

fn write_stereo_sink(path: &Path, samples: &[f32]) {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec).unwrap();
    for sample in samples {
        writer.write_sample(*sample).unwrap();
    }
    writer.finalize().unwrap();
}

#[test]
fn temporary_root_permissions_are_private() {
    let dir = TempDir::new(&unique_prefix()).unwrap();

    assert_eq!(
        fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777,
        0o700
    );
}

#[test]
fn temporary_root_cleanup_is_explicit_and_idempotent() {
    let mut existing = TempDir::new(&unique_prefix()).unwrap();
    let existing_path = existing.path().to_owned();
    existing.cleanup().unwrap();
    assert!(!existing_path.exists());
    existing.cleanup().unwrap();

    let mut absent = TempDir::new(&unique_prefix()).unwrap();
    fs::remove_dir_all(absent.path()).unwrap();
    absent.cleanup().unwrap();
}

struct TempDir {
    path: PathBuf,
    cleaned: bool,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, String> {
        let path = std::env::temp_dir().join(prefix);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|_| "could not create peer directory".to_owned())?;
        Ok(Self {
            path,
            cleaned: false,
        })
    }

    fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn cleanup(&mut self) -> Result<(), String> {
        if self.cleaned {
            return Ok(());
        }
        match fs::remove_dir_all(&self.path) {
            Ok(()) => {
                self.cleaned = true;
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.cleaned = true;
                Ok(())
            }
            Err(_) => Err("could not remove peer directory".to_owned()),
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

fn unique_prefix() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before Unix epoch")
        .as_nanos();
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    format!(
        "resonance-isolated-direct-link-{}-{nanos}-{sequence}",
        std::process::id()
    )
}

#[test]
#[ignore = "requires Docker"]
fn isolated_containers_exchange_direct_link_audio() {
    if let Err(error) = run_isolated_direct_link(SOURCE_SECS, Network::Steady) {
        panic!("isolated direct-link scenario failed: {error}");
    }
}

#[test]
#[ignore = "requires Docker"]
fn call_survives_a_dropped_network_link() {
    let outage = Outage {
        start: "ip link set eth0 down",
        end: "ip link set eth0 up",
    };
    if let Err(error) = run_isolated_direct_link(OUTAGE_SOURCE_SECS, Network::Outage(outage)) {
        panic!("dropped-link scenario failed: {error}");
    }
}

#[test]
#[ignore = "requires Docker"]
fn call_survives_temporarily_blocked_udp() {
    let outage = Outage {
        start: "iptables -A INPUT -p udp -j DROP && iptables -A OUTPUT -p udp -j DROP",
        end: "iptables -F",
    };
    if let Err(error) = run_isolated_direct_link(OUTAGE_SOURCE_SECS, Network::Outage(outage)) {
        panic!("blocked-UDP scenario failed: {error}");
    }
}

#[test]
#[ignore = "requires Docker"]
fn sound_stays_continuous_over_an_uneven_lossy_network() {
    if let Err(error) = run_isolated_direct_link(OUTAGE_SOURCE_SECS, Network::Uneven) {
        panic!("uneven-network scenario failed: {error}");
    }
}

#[derive(Clone, Copy)]
enum Network {
    Steady,
    Outage(Outage),
    Uneven,
}

#[derive(Clone, Copy)]
struct Outage {
    start: &'static str,
    end: &'static str,
}

fn run_isolated_direct_link(source_secs: usize, network: Network) -> Result<(), String> {
    let prefix = unique_prefix();
    let mut temp = TempDir::new(&prefix)?;
    let names = DockerNames::new(prefix);
    let mut guard = DockerGuard::new(names);
    let outcome = match Scenario::new(&temp, &guard, source_secs, network) {
        Ok(mut scenario) => match scenario.run() {
            Ok(()) => Ok(()),
            Err(error) => Err(format!("{error}\n{}", scenario.failure_diagnostics())),
        },
        Err(error) => Err(error),
    };

    let docker_cleanup = guard.cleanup();
    let temp_cleanup = temp.cleanup();
    finish_with_cleanup(outcome, [docker_cleanup, temp_cleanup])
}

struct DockerNames {
    prefix: String,
    minter_container: String,
    joiner_container: String,
    network: String,
}

impl DockerNames {
    fn new(prefix: String) -> Self {
        Self {
            minter_container: format!("{prefix}-minter"),
            joiner_container: format!("{prefix}-joiner"),
            network: format!("{prefix}-network"),
            prefix,
        }
    }
}

struct DockerGuard {
    names: DockerNames,
    cleaned: bool,
}

impl DockerGuard {
    fn new(names: DockerNames) -> Self {
        Self {
            names,
            cleaned: false,
        }
    }

    fn cleanup(&mut self) -> Result<(), String> {
        if self.cleaned {
            return Ok(());
        }

        let mut cleanup_results = Vec::new();
        match run_docker(
            &["container", "ls", "--all", "--format", "{{.Names}}"],
            DOCKER_TIMEOUT,
        ) {
            Ok(output) => {
                for container in [&self.names.minter_container, &self.names.joiner_container] {
                    if !has_owned_prefix(&self.names.prefix, container) {
                        cleanup_results.push(Err(format!(
                            "refused to remove unowned Docker container {container}"
                        )));
                    } else if is_exact_name_listed(&output.stdout, container) {
                        cleanup_results.push(
                            run_docker(
                                &["container", "rm", "--force", container],
                                DOCKER_TIMEOUT,
                            )
                            .map(|_| ())
                            .map_err(|error| {
                                format!(
                                    "could not remove test-owned Docker container {container}: {error}"
                                )
                            }),
                        );
                    }
                }
            }
            Err(error) => cleanup_results.push(Err(format!(
                "could not list test-owned Docker containers: {error}"
            ))),
        }

        match run_docker(&["network", "ls", "--format", "{{.Name}}"], DOCKER_TIMEOUT) {
            Ok(output) => {
                let network = &self.names.network;
                if !has_owned_prefix(&self.names.prefix, network) {
                    cleanup_results.push(Err(format!(
                        "refused to remove unowned Docker network {network}"
                    )));
                } else if is_exact_name_listed(&output.stdout, network) {
                    cleanup_results.push(
                        run_docker(&["network", "rm", network], DOCKER_TIMEOUT)
                            .map(|_| ())
                            .map_err(|error| {
                                format!(
                                    "could not remove test-owned Docker network {network}: {error}"
                                )
                            }),
                    );
                }
            }
            Err(error) => cleanup_results.push(Err(format!(
                "could not list test-owned Docker networks: {error}"
            ))),
        }

        let result = finish_with_cleanup(Ok(()), cleanup_results)
            .and_then(|()| assert_resources_absent(&self.names));
        self.cleaned = result.is_ok();
        result
    }
}

impl Drop for DockerGuard {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

struct Scenario<'a> {
    guard: &'a DockerGuard,
    source_secs: usize,
    network: Network,
    minter_dir: PathBuf,
    joiner_dir: PathBuf,
    minter_started: bool,
    joiner_started: bool,
    capability: Option<String>,
}

impl<'a> Scenario<'a> {
    fn new(
        temp: &TempDir,
        guard: &'a DockerGuard,
        source_secs: usize,
        network: Network,
    ) -> Result<Self, String> {
        let minter_dir = temp.path().join("minter");
        let joiner_dir = temp.path().join("joiner");
        fs::create_dir(&minter_dir).map_err(|_| "could not create minter directory".to_owned())?;
        fs::create_dir(&joiner_dir).map_err(|_| "could not create joiner directory".to_owned())?;
        write_source(&minter_dir.join("source.wav"), 440.0, source_secs)?;
        write_source(&joiner_dir.join("source.wav"), 1000.0, source_secs)?;
        Ok(Self {
            guard,
            source_secs,
            network,
            minter_dir,
            joiner_dir,
            minter_started: false,
            joiner_started: false,
            capability: None,
        })
    }

    fn run(&mut self) -> Result<(), String> {
        let image = build_image()?;
        run_docker(
            &[
                "network",
                "create",
                "--driver",
                "bridge",
                &self.guard.names.network,
            ],
            DOCKER_TIMEOUT,
        )?;

        let minter_mount = mount_argument(&self.minter_dir);
        let minter_args = [
            "run",
            "--detach",
            "--name",
            &self.guard.names.minter_container,
            "--network",
            &self.guard.names.network,
            "--mount",
            &minter_mount,
            &image,
            "--headless",
            "--source",
            "/peer/source.wav",
            "--sink",
            "/peer/sink.wav",
            "--events",
            "/peer/events.jsonl",
            "--mint-link",
            "/peer/link",
        ];
        self.minter_started = true;
        let deadline =
            Instant::now() + Duration::from_secs(self.source_secs as u64) + CALL_OVERHEAD;
        run_before_deadline(&minter_args, deadline)?;

        let minter_ip = container_ipv4(&self.guard.names.minter_container, deadline)?;
        let capability_bytes = wait_for_file(&self.minter_dir.join("link"), deadline)?;
        let capability = std::str::from_utf8(&capability_bytes)
            .map_err(|_| "minter published a non-text capability".to_owned())?;
        if !capability_contains_minter_ip(capability, minter_ip)
            .map_err(|_| "minter published an invalid capability".to_owned())?
        {
            return Err("minter capability omitted its bridge address".to_owned());
        }
        self.capability = Some(capability.to_owned());
        fs::write(self.joiner_dir.join("link"), &capability_bytes)
            .map_err(|_| "could not copy capability to joiner directory".to_owned())?;

        let joiner_mount = mount_argument(&self.joiner_dir);
        let joiner_args = [
            "run",
            "--detach",
            "--name",
            &self.guard.names.joiner_container,
            "--cap-add",
            "NET_ADMIN",
            "--network",
            &self.guard.names.network,
            "--mount",
            &joiner_mount,
            &image,
            "--headless",
            "--source",
            "/peer/source.wav",
            "--sink",
            "/peer/sink.wav",
            "--events",
            "/peer/events.jsonl",
            "--join-link",
            "/peer/link",
        ];
        self.joiner_started = true;
        run_before_deadline(&joiner_args, deadline)?;

        let joiner_ip = container_ipv4(&self.guard.names.joiner_container, deadline)?;
        validate_container_addresses(minter_ip, joiner_ip).map_err(|_| {
            "containers did not receive distinct non-loopback IPv4 addresses".to_owned()
        })?;

        match self.network {
            Network::Steady => {}
            Network::Outage(outage) => self.interrupt_joiner(outage, deadline)?,
            Network::Uneven => {
                self.wait_until_joined(deadline)?;
                let joiner = &self.guard.names.joiner_container;
                run_before_deadline(&["exec", joiner, "sh", "-c", UNEVEN_NETWORK], deadline)?;
            }
        }

        let (minter_status, joiner_status) = wait_for_pair(
            &self.guard.names.minter_container,
            &self.guard.names.joiner_container,
            deadline,
        )?;
        if minter_status != 0 || joiner_status != 0 {
            return Err("isolated peer exited unsuccessfully".to_owned());
        }
        if !contains_peer_connected(&self.minter_dir.join("events.jsonl"))?
            || !contains_peer_connected(&self.joiner_dir.join("events.jsonl"))?
        {
            return Err("isolated peers did not both report peer_connected".to_owned());
        }
        inspect_peer_audio(&self.minter_dir.join("sink.wav"))
            .map_err(|_| "minter sink lacks finite non-silent peer audio".to_owned())?;
        inspect_peer_audio(&self.joiner_dir.join("sink.wav"))
            .map_err(|_| "joiner sink lacks finite non-silent peer audio".to_owned())?;
        if self.minter_dir.join("link").exists() {
            return Err("minter left its owned capability behind".to_owned());
        }
        match self.network {
            Network::Steady => {}
            Network::Outage(_) => self.verify_recovery()?,
            Network::Uneven => self.verify_continuous_sound()?,
        }
        Ok(())
    }

    fn wait_until_joined(&self, deadline: Instant) -> Result<(), String> {
        while !contains_peer_connected(&self.joiner_dir.join("events.jsonl"))? {
            if Instant::now() >= deadline {
                return Err("joiner did not connect in time".to_owned());
            }
            sleep(POLL_INTERVAL);
        }
        Ok(())
    }

    fn verify_continuous_sound(&self) -> Result<(), String> {
        let sink = self.minter_dir.join("sink.wav");
        let dropouts = dropout_share(&sink, self.source_secs)
            .map_err(|_| "the minter did not hear the whole call".to_owned())?;
        if dropouts > MOST_DROPOUTS {
            return Err(format!("{:.1}% of the sound dropped out", dropouts * 100.0));
        }
        Ok(())
    }

    fn interrupt_joiner(&self, outage: Outage, deadline: Instant) -> Result<(), String> {
        let joiner = &self.guard.names.joiner_container;
        self.wait_until_joined(deadline)?;
        sleep(BEFORE_OUTAGE);
        run_before_deadline(&["exec", joiner, "sh", "-c", outage.start], deadline)?;
        sleep(OUTAGE);
        run_before_deadline(&["exec", joiner, "sh", "-c", outage.end], deadline)?;
        Ok(())
    }

    fn verify_recovery(&self) -> Result<(), String> {
        if !contains_media_send_failures(&self.joiner_dir.join("events.jsonl"))? {
            return Err("the outage did not make any joiner media sends fail".to_owned());
        }
        for (role, dir) in [("minter", &self.minter_dir), ("joiner", &self.joiner_dir)] {
            if !has_audible_tail(&dir.join("sink.wav"), RECOVERED_TAIL_SECS)
                .map_err(|_| format!("could not read {role} sink"))?
            {
                return Err(format!("{role} heard nothing after the outage"));
            }
        }
        Ok(())
    }

    fn failure_diagnostics(&self) -> String {
        let capability = self.capability.clone().or_else(|| {
            fs::read(self.minter_dir.join("link"))
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
        });
        let mut diagnostics = String::new();
        for (role, started, container) in [
            (
                "minter",
                self.minter_started,
                self.guard.names.minter_container.as_str(),
            ),
            (
                "joiner",
                self.joiner_started,
                self.guard.names.joiner_container.as_str(),
            ),
        ] {
            if !started {
                continue;
            }
            let output = match run_docker(&["logs", container], DOCKER_TIMEOUT) {
                Ok(output) => output.text(),
                Err(error) => error,
            };
            let output = capability.as_deref().map_or(output.clone(), |capability| {
                redact_capability(&output, capability)
            });
            diagnostics.push_str(&format!("\n{role} logs:\n{output}"));
        }
        diagnostics
    }
}

#[test]
fn quiet_build_output_contains_exactly_one_image_reference() {
    assert_eq!(
        built_image_reference("sha256:0123456789abcdef\n").unwrap(),
        "sha256:0123456789abcdef"
    );
    assert!(built_image_reference("").is_err());
    assert!(built_image_reference("sha256:first sha256:second").is_err());
}

fn built_image_reference(stdout: &str) -> Result<&str, String> {
    let mut references = stdout.split_whitespace();
    let reference = references
        .next()
        .ok_or_else(|| "Docker did not report exactly one built image reference".to_owned())?;
    if references.next().is_some() {
        return Err("Docker did not report exactly one built image reference".to_owned());
    }
    Ok(reference)
}

fn build_image() -> Result<String, String> {
    let output = run_docker(
        &[
            "build",
            "--quiet",
            "--tag",
            IMAGE,
            "--file",
            "tests/isolated_direct_link/Dockerfile",
            ".",
        ],
        BUILD_TIMEOUT,
    )?;
    built_image_reference(&output.stdout).map(str::to_owned)
}

fn mount_argument(peer_dir: &Path) -> String {
    format!("type=bind,source={},target=/peer", peer_dir.display())
}

fn run_before_deadline(args: &[&str], deadline: Instant) -> Result<DockerOutput, String> {
    let timeout = deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| "isolated call exceeded its deadline".to_owned())?;
    run_docker(args, timeout.min(DOCKER_TIMEOUT))
}

fn container_ipv4(name: &str, deadline: Instant) -> Result<Ipv4Addr, String> {
    let output = run_before_deadline(
        &[
            "inspect",
            "--format",
            "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
            name,
        ],
        deadline,
    )?;
    output
        .stdout
        .trim()
        .parse()
        .map_err(|_| "Docker did not report a container IPv4 address".to_owned())
}

fn wait_for_file(path: &Path, deadline: Instant) -> Result<Vec<u8>, String> {
    loop {
        match fs::read(path) {
            Ok(bytes) if !bytes.is_empty() => return Ok(bytes),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("could not read minter capability".to_owned()),
        }
        if Instant::now() >= deadline {
            return Err("minter did not publish its capability before the deadline".to_owned());
        }
        sleep(POLL_INTERVAL);
    }
}

fn wait_for_pair(minter: &str, joiner: &str, deadline: Instant) -> Result<(i32, i32), String> {
    let output = run_before_deadline(&["wait", minter, joiner], deadline)?;
    let mut exit_codes = output.stdout.split_whitespace();
    let minter_status = exit_codes
        .next()
        .ok_or_else(|| "Docker omitted a container exit code".to_owned())?
        .parse()
        .map_err(|_| "Docker reported an invalid container exit code".to_owned())?;
    let joiner_status = exit_codes
        .next()
        .ok_or_else(|| "Docker omitted a container exit code".to_owned())?
        .parse()
        .map_err(|_| "Docker reported an invalid container exit code".to_owned())?;
    if exit_codes.next().is_some() {
        return Err("Docker reported unexpected container exit codes".to_owned());
    }
    Ok((minter_status, joiner_status))
}

#[test]
fn media_send_failures_need_a_second_of_lost_frames() {
    let dir = TempDir::new(&unique_prefix()).unwrap();
    let events = dir.file("events.jsonl");
    for (count, expected) in [(9, false), (100, true)] {
        fs::write(
            &events,
            format!("{{\"event\":\"stats\",\"send_failures\":{count},\"concealed\":0}}\n"),
        )
        .unwrap();
        assert_eq!(contains_media_send_failures(&events).unwrap(), expected);
    }
}

// Unroutable loopback candidates fail a handful of sends in every call; an outage fails 100 a second.
fn contains_media_send_failures(path: &Path) -> Result<bool, String> {
    let events =
        fs::read_to_string(path).map_err(|_| "could not read peer event log".to_owned())?;
    Ok(events
        .lines()
        .filter_map(|line| line.split_once("\"send_failures\":"))
        .filter_map(|(_, rest)| rest.split([',', '}']).next()?.parse::<u64>().ok())
        .any(|failures| failures >= 100))
}

#[test]
fn audible_tail_ignores_sound_before_the_tail() {
    let dir = TempDir::new(&unique_prefix()).unwrap();
    let recovered = dir.file("recovered.wav");
    let lost = dir.file("lost.wav");
    let second = vec![0.0; RATE as usize * 2];
    write_stereo_sink(&recovered, &[second.as_slice(), &[0.5, 0.5]].concat());
    write_stereo_sink(&lost, &[&[0.5, 0.5], second.as_slice()].concat());

    assert!(has_audible_tail(&recovered, 1).unwrap());
    assert!(!has_audible_tail(&lost, 1).unwrap());
}

fn has_audible_tail(path: &Path, secs: usize) -> Result<bool, InvalidSink> {
    let samples = hound::WavReader::open(path)
        .map_err(|_| InvalidSink)?
        .into_samples::<f32>()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| InvalidSink)?;
    let tail = samples.len().saturating_sub(secs * RATE as usize * 2);
    Ok(samples[tail..]
        .iter()
        .any(|sample| sample.abs() > AUDIBLE_FLOOR))
}

#[test]
fn dropout_share_counts_quiet_moments_and_missing_sound() {
    let dir = TempDir::new(&unique_prefix()).unwrap();
    let sink = dir.file("sink.wav");
    let second = RATE as usize * 2;
    let mut samples = vec![0.0; second / 2];
    samples.extend(std::iter::repeat_n(0.5, second * 8));
    let share = |samples: &[f32]| {
        write_stereo_sink(&sink, samples);
        dropout_share(&sink, 8)
    };
    assert_eq!(share(&samples).unwrap(), 0.0);
    assert!(share(&samples[..second * 5]).is_err(), "it ended early");

    samples[second * 4..second * 4 + second / 5].fill(0.0);
    let hole = share(&samples).unwrap();
    assert!((0.03..0.05).contains(&hole), "share was {hole}");

    samples[second * 3..].fill(0.0);
    assert!(share(&samples).is_err(), "it was mostly silent");
}

/// The share of 10 ms windows far quieter than usual, from two seconds after sound begins until
/// one second before `secs` of sound should end.
fn dropout_share(path: &Path, secs: usize) -> Result<f32, InvalidSink> {
    let samples = hound::WavReader::open(path)
        .map_err(|_| InvalidSink)?
        .into_samples::<f32>()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| InvalidSink)?;
    let second = RATE as usize * 2;
    let audible = |sample: &f32| sample.abs() > AUDIBLE_FLOOR;
    let first = samples.iter().position(audible).ok_or(InvalidSink)? / 2 * 2;
    let settled = samples
        .get(first + 2 * second..first + (secs - 1) * second)
        .ok_or(InvalidSink)?;
    let levels: Vec<f32> = settled
        .chunks_exact(second / 100)
        .map(|window| window.iter().map(|sample| sample * sample).sum())
        .collect();
    let mut sorted = levels.clone();
    sorted.sort_by(f32::total_cmp);
    let usual = sorted[levels.len() / 2];
    if usual <= AUDIBLE_FLOOR {
        return Err(InvalidSink);
    }
    let quiet = levels.iter().filter(|&&level| level < usual / 16.0).count();
    Ok(quiet as f32 / levels.len() as f32)
}

fn contains_peer_connected(path: &Path) -> Result<bool, String> {
    fs::read_to_string(path)
        .map(|events| {
            events
                .lines()
                .any(|line| line.contains("\"peer_connected\""))
        })
        .map_err(|_| "could not read peer event log".to_owned())
}

fn write_source(path: &Path, hz: f32, secs: usize) -> Result<(), String> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec)
        .map_err(|_| "could not create peer source WAV".to_owned())?;
    for frame in 0..RATE as usize * secs {
        writer
            .write_sample(0.45 * (TAU * hz * frame as f32 / RATE as f32).sin())
            .map_err(|_| "could not write peer source WAV".to_owned())?;
    }
    writer
        .finalize()
        .map_err(|_| "could not finalise peer source WAV".to_owned())
}

fn assert_resources_absent(names: &DockerNames) -> Result<(), String> {
    let containers_absent = run_docker(
        &["container", "ls", "--all", "--format", "{{.Names}}"],
        DOCKER_TIMEOUT,
    )
    .map_err(|error| format!("could not verify test-owned Docker containers were absent: {error}"))
    .and_then(|containers| {
        if containers
            .stdout
            .lines()
            .any(|name| name == names.minter_container || name == names.joiner_container)
        {
            Err("test-owned Docker container remained after cleanup".to_owned())
        } else {
            Ok(())
        }
    });

    let networks_absent = run_docker(&["network", "ls", "--format", "{{.Name}}"], DOCKER_TIMEOUT)
        .map_err(|error| {
            format!("could not verify test-owned Docker networks were absent: {error}")
        })
        .and_then(|networks| {
            if networks.stdout.lines().any(|name| name == names.network) {
                Err("test-owned Docker network remained after cleanup".to_owned())
            } else {
                Ok(())
            }
        });

    finish_with_cleanup(Ok(()), [containers_absent, networks_absent])
}

struct DockerOutput {
    stdout: String,
    stderr: String,
    success: bool,
}

impl DockerOutput {
    fn text(self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

fn run_docker(args: &[&str], timeout: Duration) -> Result<DockerOutput, String> {
    let mut child = Command::new("docker")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not start Docker command: {error}"))?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        terminate_and_reap(&mut child);
        return Err("could not capture Docker command output".to_owned());
    };
    let stdout_reader = spawn_reader(stdout).map_err(|error| {
        terminate_and_reap(&mut child);
        format!("could not start Docker output reader: {error}")
    })?;
    let stderr_reader = match spawn_reader(stderr) {
        Ok(reader) => reader,
        Err(error) => {
            terminate_and_reap(&mut child);
            let _ = stdout_reader.join();
            return Err(format!("could not start Docker output reader: {error}"));
        }
    };

    let status = wait_for_docker(&mut child, args, Instant::now() + timeout);
    let stdout = join_reader(stdout_reader);
    let stderr = join_reader(stderr_reader);
    let status = status?;
    let output = DockerOutput {
        stdout: String::from_utf8_lossy(&stdout?).into_owned(),
        stderr: String::from_utf8_lossy(&stderr?).into_owned(),
        success: status.success(),
    };
    if output.success {
        Ok(output)
    } else {
        Err(format!(
            "Docker command failed ({}): {}",
            args.join(" "),
            output.text()
        ))
    }
}

fn spawn_reader<R>(mut reader: R) -> io::Result<JoinHandle<io::Result<Vec<u8>>>>
where
    R: Read + Send + 'static,
{
    thread::Builder::new().spawn(move || {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

fn join_reader(reader: JoinHandle<io::Result<Vec<u8>>>) -> Result<Vec<u8>, String> {
    reader
        .join()
        .map_err(|_| "Docker output reader panicked".to_owned())?
        .map_err(|error| format!("could not collect Docker command output: {error}"))
}

fn wait_for_docker(
    child: &mut Child,
    args: &[&str],
    deadline: Instant,
) -> Result<ExitStatus, String> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => sleep(POLL_INTERVAL),
            Ok(None) => {
                terminate_and_reap(child);
                return Err(format!("Docker command timed out: {}", args.join(" ")));
            }
            Err(error) => {
                terminate_and_reap(child);
                return Err(format!("could not wait for Docker command: {error}"));
            }
        }
    }
}

fn terminate_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn capability_uri(endpoints: &[[u8; 4]], secret: [u8; 32]) -> String {
    let mut payload = vec![2, endpoints.len() as u8];
    for endpoint in endpoints {
        payload.extend_from_slice(endpoint);
        payload.extend_from_slice(&9000_u16.to_be_bytes());
    }
    payload.extend_from_slice(&[0; 2 + 32]);
    payload.extend_from_slice(&secret);
    format!("{CAPABILITY_PREFIX}{}", URL_SAFE_NO_PAD.encode(payload))
}
