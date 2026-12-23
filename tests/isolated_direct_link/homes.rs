use super::*;

const STUN: &str = "198.51.100.5:3478";
const HOUSEHOLD_DEADLINE: Duration = Duration::from_secs(20);
const ROUTER_MEMORY: Duration = Duration::from_secs(30);
const READINESS_LIMIT_MS: std::ops::Range<u64> = 9_500..11_500;

#[test]
#[ignore = "requires Docker"]
fn a_reply_code_connects_two_homes() {
    run("friendly", "friendly", 8, |homes| {
        let mut call = homes.exchange_codes()?;
        call.finish()
    });
}

#[test]
#[ignore = "requires Docker"]
fn a_code_pasted_after_a_minute_connects_through_two_layers_of_router() {
    run("double", "friendly", 8, |homes| {
        let unrefreshed = homes.ask_public_port("minter")?;
        homes.offer_codes()?;
        sleep(ROUTER_MEMORY * 2);
        // Linux reuses an expired port and other routers may not, so connecting alone proves nothing.
        for home in ["minter", "joiner"] {
            if !homes.router_remembers(home, homes.public_port(home)?)? {
                return Err(format!("the {home} let its router mapping expire"));
            }
        }
        if homes.router_remembers("minter", unrefreshed)? {
            return Err("the router kept a mapping nobody refreshed".to_owned());
        }
        let mut call = homes.paste()?;
        call.finish()
    });
}

#[test]
#[ignore = "requires Docker"]
fn a_strict_router_fails_visibly_and_the_link_keeps_listening() {
    for minter in ["friendly", "strict"] {
        run(minter, "strict", 8, |homes| {
            homes.exchange_codes()?;
            let failed = homes.wait_for("minter", "reply_failed", HOUSEHOLD_DEADLINE)?;
            let accepted = homes.wait_for("minter", "reply_accepted", Duration::ZERO)?;
            if !READINESS_LIMIT_MS.contains(&(failed - accepted)) {
                return Err(format!("failure took {} ms", failed - accepted));
            }
            for home in ["minter", "joiner"] {
                if homes.exit_code(home)?.is_some() {
                    return Err(format!("{home} exited after a failed attempt"));
                }
                if homes.log(home)?.contains("\"peer_connected\"") {
                    return Err(format!("{home} announced a peer"));
                }
            }
            if !homes.file("minter", "link").exists() {
                return Err("minter withdrew its link".to_owned());
            }
            Ok(())
        });
    }
}

#[test]
#[ignore = "requires Docker"]
fn a_call_between_homes_resumes_after_a_minute_offline() {
    run("friendly", "friendly", 85, |homes| {
        let mut call = homes.exchange_codes()?;
        homes.wait_for("joiner", "peer_connected", HOUSEHOLD_DEADLINE)?;
        sleep(Duration::from_secs(3));
        homes.exec(&["ip", "-n", "joiner-router", "link", "set", "inside", "down"])?;
        sleep(ROUTER_MEMORY * 2);
        homes.exec(&["ip", "-n", "joiner-router", "link", "set", "inside", "up"])?;
        for home in ["minter", "joiner"] {
            homes.wait_for(home, "interrupted", HOUSEHOLD_DEADLINE)?;
            homes.wait_for(home, "resumed", HOUSEHOLD_DEADLINE)?;
        }
        call.finish()?;
        for home in ["minter", "joiner"] {
            let log = homes.log(home)?;
            if log.matches("\"peer_connected\"").count() != 1
                || log.contains("\"public_address_changed\"")
            {
                return Err(format!("{home} did not keep one call"));
            }
            if !has_audible_tail(&homes.file(home, "sink.wav"), RECOVERED_TAIL_SECS)
                .map_err(|_| "could not read a sink".to_owned())?
            {
                return Err(format!("{home} heard nothing after the outage"));
            }
        }
        Ok(())
    });
}

fn run(
    minter_router: &str,
    joiner_router: &str,
    source_secs: usize,
    scenario: impl FnOnce(&Homes) -> Result<(), String>,
) {
    let outcome = Homes::start(minter_router, joiner_router, source_secs).and_then(|mut homes| {
        let outcome = homes
            .assert_isolated()
            .and_then(|()| scenario(&homes))
            .and_then(|()| homes.assert_codes_stay_private())
            .map_err(|error| format!("{error}\n{}", homes.failure_logs()));
        finish_with_cleanup(outcome, homes.cleanup())
    });
    if let Err(error) = outcome {
        panic!("{minter_router} and {joiner_router} homes failed: {error}");
    }
}

struct Homes {
    container: String,
    temp: TempDir,
    source_secs: usize,
}

struct Call<'a> {
    homes: &'a Homes,
}

impl Homes {
    fn start(minter: &str, joiner: &str, source_secs: usize) -> Result<Self, String> {
        let image = build_image()?;
        let prefix = unique_prefix();
        let temp = TempDir::new(&prefix)?;
        for (home, hz) in [("minter", 440.0), ("joiner", 1000.0)] {
            fs::create_dir(temp.file(home)).map_err(|_| "could not create a home".to_owned())?;
            write_source(&temp.file(home).join("source.wav"), hz, source_secs)?;
        }
        let homes = Self {
            container: format!("{prefix}-homes"),
            temp,
            source_secs,
        };
        run_docker(
            &[
                "run",
                "--detach",
                "--privileged",
                "--name",
                &homes.container,
                "--mount",
                &mount_argument(homes.temp.path()),
                "--entrypoint",
                "homes.sh",
                &image,
                minter,
                joiner,
            ],
            DOCKER_TIMEOUT,
        )?;
        let deadline = Instant::now() + HOUSEHOLD_DEADLINE;
        while homes.ask_public_port("joiner").is_err() {
            if Instant::now() >= deadline {
                return Err(format!("homes did not start\n{}", homes.failure_logs()));
            }
            sleep(Duration::from_millis(200));
        }
        Ok(homes)
    }

    fn exec(&self, command: &[&str]) -> Result<String, String> {
        run_docker(
            &[&["exec", self.container.as_str()], command].concat(),
            DOCKER_TIMEOUT,
        )
        .map(|output| output.stdout)
    }

    fn file(&self, home: &str, name: &str) -> PathBuf {
        self.temp.file(home).join(name)
    }

    fn log(&self, home: &str) -> Result<String, String> {
        fs::read_to_string(self.file(home, "events.jsonl"))
            .map_err(|_| format!("could not read the {home} log"))
    }

    fn assert_isolated(&self) -> Result<(), String> {
        for address in ["10.12.0.2", "198.51.100.112"] {
            let dial = format!("ip netns exec minter timeout 1 bash -c '</dev/tcp/{address}/9'");
            if self.exec(&["bash", "-c", &dial]).is_ok() {
                return Err(format!("the minter could reach {address} directly"));
            }
        }
        Ok(())
    }

    fn ask_public_port(&self, home: &str) -> Result<u16, String> {
        let output = self.exec(&[
            "ip",
            "netns",
            "exec",
            home,
            "turnutils_stunclient",
            "198.51.100.5",
        ])?;
        output
            .lines()
            .find_map(|line| line.split_once("reflexive addr:")?.1.rsplit_once(':'))
            .and_then(|(_, port)| port.trim().parse().ok())
            .ok_or_else(|| "the STUN server did not answer".to_owned())
    }

    fn router_remembers(&self, home: &str, port: u16) -> Result<bool, String> {
        let router = format!("{home}-router");
        self.exec(&[
            "ip",
            "netns",
            "exec",
            &router,
            "conntrack",
            "-L",
            "-p",
            "udp",
        ])
        .map(|entries| entries.contains(&format!("dport={port} ")))
    }

    fn launch(&self, home: &str, link_option: &str) -> Result<(), String> {
        let command = format!(
            "ip netns exec {home} resonance --headless --source /peer/{home}/source.wav \
             --sink /peer/{home}/sink.wav --events /peer/{home}/events.jsonl \
             {link_option} /peer/{home}/link --reply /peer/{home}/reply --stun {STUN} \
             > /peer/{home}/output 2>&1; echo $? > /peer/{home}/exit"
        );
        run_docker(
            &["exec", "--detach", &self.container, "sh", "-c", &command],
            DOCKER_TIMEOUT,
        )
        .map(|_| ())
    }

    fn exchange_codes(&self) -> Result<Call<'_>, String> {
        self.offer_codes()?;
        self.paste()
    }

    fn offer_codes(&self) -> Result<(), String> {
        self.launch("minter", "--mint-link")?;
        self.carry("link", "minter", "joiner")?;
        self.launch("joiner", "--join-link")?;
        wait_for_file(
            &self.file("joiner", "reply"),
            Instant::now() + HOUSEHOLD_DEADLINE,
        )
        .map(|_| ())
    }

    fn paste(&self) -> Result<Call<'_>, String> {
        self.carry("reply", "joiner", "minter")?;
        Ok(Call { homes: self })
    }

    fn public_port(&self, home: &str) -> Result<u16, String> {
        self.log(home)?
            .lines()
            .find(|line| line.starts_with("{\"event\":\"public_address\""))
            .and_then(|line| line.split_once("\"address\":\"")?.1.split_once('"'))
            .and_then(|(address, _)| address.rsplit_once(':')?.1.parse().ok())
            .ok_or_else(|| format!("{home} did not learn a public address"))
    }

    fn carry(&self, name: &str, from: &str, to: &str) -> Result<(), String> {
        let code = wait_for_file(&self.file(from, name), Instant::now() + HOUSEHOLD_DEADLINE)?;
        fs::write(self.file(from, &format!("{name}.sent")), &code)
            .and_then(|()| fs::write(self.file(to, &format!("{name}.partial")), &code))
            .and_then(|()| {
                fs::rename(
                    self.file(to, &format!("{name}.partial")),
                    self.file(to, name),
                )
            })
            .map_err(|_| format!("could not carry the {name}"))
    }

    fn wait_for(&self, home: &str, event: &str, timeout: Duration) -> Result<u64, String> {
        let deadline = Instant::now() + timeout;
        let prefix = format!("{{\"event\":\"{event}\",\"t\":");
        loop {
            let log = self.log(home).unwrap_or_default();
            let time = log.lines().find_map(|line| {
                line.strip_prefix(&prefix)?
                    .split([',', '}'])
                    .next()?
                    .parse()
                    .ok()
            });
            if let Some(time) = time {
                return Ok(time);
            }
            if Instant::now() >= deadline {
                return Err(format!("{home} never logged {event}"));
            }
            sleep(Duration::from_millis(50));
        }
    }

    fn exit_code(&self, home: &str) -> Result<Option<i32>, String> {
        match fs::read_to_string(self.file(home, "exit")) {
            Ok(code) => Ok(code.trim().parse().ok()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(format!("could not read the {home} exit code")),
        }
    }

    fn sent_codes(&self) -> Vec<String> {
        [("minter", "link.sent"), ("joiner", "reply.sent")]
            .iter()
            .filter_map(|(home, name)| fs::read_to_string(self.file(home, name)).ok())
            .filter_map(|code| Some(code.rsplit_once('/')?.1.to_owned()))
            .collect()
    }

    fn assert_codes_stay_private(&self) -> Result<(), String> {
        let codes = self.sent_codes();
        if codes.len() != 2 {
            return Err("both codes must have been exchanged".to_owned());
        }
        for home in ["minter", "joiner"] {
            let output = fs::read_to_string(self.file(home, "output")).unwrap_or_default();
            let seen = self.log(home)? + &output;
            let leaks = ["resonance://", "ice-pwd", "fingerprint"];
            if codes.iter().any(|code| seen.contains(code))
                || leaks.iter().any(|leak| seen.contains(leak))
            {
                return Err(format!("{home} wrote a secret to its log or output"));
            }
        }
        Ok(())
    }

    fn failure_logs(&self) -> String {
        let mut logs = run_docker(&["logs", &self.container], DOCKER_TIMEOUT)
            .map_or_else(|error| error, DockerOutput::text);
        for home in ["minter", "joiner"] {
            let output = fs::read_to_string(self.file(home, "output")).unwrap_or_default();
            let events = self.log(home).unwrap_or_default();
            logs.push_str(&format!("\n{home}:\n{output}\n{events}"));
        }
        self.sent_codes()
            .iter()
            .fold(logs, |logs, code| logs.replace(code, "<redacted code>"))
    }

    fn cleanup(&mut self) -> [Result<(), String>; 2] {
        [
            run_docker(&["rm", "--force", &self.container], DOCKER_TIMEOUT).map(|_| ()),
            self.temp.cleanup(),
        ]
    }
}

impl Drop for Homes {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "--force", &self.container])
            .output();
    }
}

impl Call<'_> {
    fn finish(&mut self) -> Result<(), String> {
        let homes = self.homes;
        let timeout = Duration::from_secs(homes.source_secs as u64) + HOUSEHOLD_DEADLINE;
        for home in ["minter", "joiner"] {
            homes.wait_for(home, "peer_connected", HOUSEHOLD_DEADLINE)?;
            homes.wait_for(home, "worker_exit", timeout)?;
        }
        let deadline = Instant::now() + HOUSEHOLD_DEADLINE;
        for home in ["minter", "joiner"] {
            while homes.exit_code(home)?.is_none() && Instant::now() < deadline {
                sleep(POLL_INTERVAL);
            }
            if homes.exit_code(home)? != Some(0) {
                return Err(format!("{home} did not exit cleanly"));
            }
            inspect_peer_audio(&homes.file(home, "sink.wav"))
                .map_err(|_| format!("{home} heard no valid audio"))?;
        }
        if homes.file("minter", "link").exists() || homes.file("joiner", "reply").exists() {
            return Err("a published code was left behind".to_owned());
        }
        Ok(())
    }
}
