use super::*;

const STUN: &str = "198.51.100.5:3478";
const MINTER_HZ: f32 = 440.0;
const JOINER_HZ: f32 = 1000.0;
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
        }
        Ok(())
    });
}

#[test]
#[ignore = "requires Docker"]
fn the_app_connects_recovers_and_moves_between_homes() {
    run_homes("friendly", "friendly", 1, |homes| {
        let (host, guest) = (App::open(homes, "minter")?, App::open(homes, "joiner")?);
        host.press("l")?;
        let link = host.wait_for_code("join")?;
        host.press("Escape")?;
        guest.enter_code("j", "[Enter] join", &link)?;
        let code = guest.wait_for_code("reply")?;

        host.enter_code("r", "Paste reply code", "not a code")?;
        host.wait_for("not for this link")?;
        host.press("Escape")?;
        host.enter_code("r", "Paste reply code", &code)?;
        host.wait_for("Securely connected")?;
        guest.wait_for("Securely connected")?;
        guest.press("m")?;
        host.wait_for("(muted)")?;

        homes.exec(&["ip", "-n", "joiner-router", "link", "set", "inside", "down"])?;
        host.wait_for("Reconnecting")?;
        guest.wait_for("Reconnecting")?;
        sleep(ROUTER_MEMORY);
        guest.wait_for("Reconnecting")?;
        homes.exec(&["ip", "-n", "joiner-router", "link", "set", "inside", "up"])?;
        host.wait_for("Securely connected")?;
        guest.wait_for("Securely connected")?;

        homes.exec(&["homes.sh", "move", "joiner", "12"])?;
        guest.wait_for("Your network changed.")?;
        let moved_code = guest.wait_for_code("reply")?;
        if moved_code == code {
            return Err("the guest's new network gave the old code".to_owned());
        }
        host.enter_code("r", "Paste reply code", &moved_code)?;
        host.wait_for("Securely connected")?;
        guest.wait_for("Securely connected")?;

        guest.press("q")?;
        guest.wait_for("exited 0")?;
        host.wait_for("Relistening")?;
        host.press("q")?;
        host.wait_for("exited 0")?;
        let codes = [link, code, moved_code].map(|code| payload(&code));
        for app in [&host, &guest] {
            let read_log = format!("cat /tmp/{}/resonance-*.jsonl", app.home);
            assert_private(app.home, &homes.exec(&["sh", "-c", &read_log])?, &codes)?;
        }
        Ok(())
    });
}

struct App<'a> {
    homes: &'a Homes,
    home: &'static str,
}

impl<'a> App<'a> {
    fn open(homes: &'a Homes, home: &'static str) -> Result<Self, String> {
        let command = format!(
            "mkdir -p /tmp/{home}; cd /tmp/{home}; ip netns exec {home} resonance; \
             echo exited $?; sleep 600"
        );
        homes.exec(&[
            "env",
            "LANG=C.UTF-8",
            "TERM=xterm-256color",
            "tmux",
            "-u",
            "new-session",
            "-d",
            "-s",
            home,
            "-x",
            "120",
            "-y",
            "24",
            &command,
        ])?;
        let app = Self { homes, home };
        app.wait_for("Idle")?;
        Ok(app)
    }

    fn screen(&self) -> Result<String, String> {
        self.homes.exec(&[
            "env",
            "LANG=C.UTF-8",
            "tmux",
            "capture-pane",
            "-p",
            "-t",
            self.home,
        ])
    }

    fn press(&self, key: &str) -> Result<(), String> {
        self.homes
            .exec(&["tmux", "send-keys", "-t", self.home, key])
            .map(|_| ())
    }

    fn enter_code(&self, key: &str, window: &str, code: &str) -> Result<(), String> {
        self.press(key)?;
        self.wait_for(window)?;
        let paste = self.homes.temp.file("paste");
        fs::write(&paste, code).map_err(|_| "could not write the paste".to_owned())?;
        self.homes.exec(&["tmux", "load-buffer", "/peer/paste"])?;
        self.homes
            .exec(&["tmux", "paste-buffer", "-p", "-t", self.home])?;
        self.press("Enter")
    }

    fn wait_for(&self, text: &str) -> Result<(), String> {
        self.wait_until(text, |screen| screen.contains(text).then_some(()))
    }

    fn wait_for_code(&self, kind: &str) -> Result<String, String> {
        let prefix = format!("resonance://{kind}/");
        let code = self.wait_until(&prefix, |screen| {
            let rows: Vec<_> = screen
                .lines()
                .filter_map(|line| {
                    line.split('│')
                        .map(str::trim)
                        .find(|cell| is_code_row(cell))
                })
                .collect();
            let code = rows.concat();
            code.starts_with(&prefix).then_some(code)
        })?;
        self.wait_for("Copied")?;
        let clipboard = format!("/tmp/{}/clipboard", self.home);
        if self.homes.exec(&["cat", &clipboard])? != code {
            return Err(format!("{} copied something else", self.home));
        }
        Ok(code)
    }

    fn wait_until<T>(&self, wanted: &str, found: impl Fn(&str) -> Option<T>) -> Result<T, String> {
        let deadline = Instant::now() + HOUSEHOLD_DEADLINE * 2;
        loop {
            let screen = self.screen()?;
            if let Some(found) = found(&screen) {
                return Ok(found);
            }
            if Instant::now() >= deadline {
                let screen: Vec<_> = screen
                    .lines()
                    .map(|line| {
                        match line
                            .split('│')
                            .map(str::trim)
                            .find(|cell| is_code_row(cell))
                        {
                            Some(code) => line.replace(code, "<redacted code>"),
                            None => line.to_owned(),
                        }
                    })
                    .collect();
                let screen = screen.join("\n");
                return Err(format!("{} never showed {wanted}:\n{screen}", self.home));
            }
            sleep(Duration::from_millis(100));
        }
    }
}

fn payload(code: &str) -> String {
    code.rsplit('/').next().unwrap_or(code).to_owned()
}

fn assert_private(home: &str, seen: &str, codes: &[String]) -> Result<(), String> {
    let markers = ["resonance://", "ice-pwd", "ice-ufrag", "fingerprint"];
    if codes.iter().any(|code| seen.contains(code))
        || markers.iter().any(|marker| seen.contains(marker))
    {
        return Err(format!("{home} wrote a secret to its log or output"));
    }
    Ok(())
}

fn is_code_row(cell: &str) -> bool {
    cell.len() >= 20
        && cell
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b":/_-".contains(&byte))
}

#[test]
fn a_steady_tone_must_be_the_right_one_and_unbroken() {
    let dir = TempDir::new(&unique_prefix()).unwrap();
    let sink = dir.file("sink.wav");
    let secs = RECOVERED_TAIL_SECS + 2;
    let write = |hz: f32, gap: std::ops::Range<usize>| {
        let samples: Vec<_> = (0..RATE as usize * secs)
            .flat_map(|frame| {
                let level = if gap.contains(&frame) { 0.0 } else { 0.3 };
                [level * (TAU * hz * frame as f32 / RATE as f32).sin(); 2]
            })
            .collect();
        write_stereo_sink(&sink, &samples);
        ends_with_steady_tone(&sink, JOINER_HZ, MINTER_HZ).unwrap()
    };
    let end = RATE as usize * secs;

    assert!(write(JOINER_HZ, 0..0));
    assert!(!write(MINTER_HZ, 0..0));
    assert!(!write(
        JOINER_HZ,
        end - 2 * RATE as usize..end - RATE as usize
    ));
}

fn ends_with_steady_tone(path: &Path, wanted: f32, unwanted: f32) -> Result<bool, String> {
    let samples = hound::WavReader::open(path)
        .and_then(|reader| reader.into_samples::<f32>().collect::<Result<Vec<_>, _>>())
        .map_err(|_| "could not read a sink".to_owned())?;
    let left: Vec<f32> = samples.iter().step_by(2).copied().collect();
    let block = RATE as usize / 2;
    // The last block holds the end of the source and the room's echo.
    let end = left.len().saturating_sub(block);
    let start = end.saturating_sub(RECOVERED_TAIL_SECS * RATE as usize);
    let blocks = left[start..end].as_chunks::<{ RATE as usize / 2 }>().0;
    Ok(blocks.len() == RECOVERED_TAIL_SECS * 2
        && blocks.iter().all(|block| {
            let heard = tone_level(block, wanted);
            heard > 0.01 && heard > 10.0 * tone_level(block, unwanted)
        }))
}

fn tone_level(samples: &[f32], hz: f32) -> f32 {
    let (sin, cos) = samples
        .iter()
        .enumerate()
        .fold((0.0, 0.0), |(sin, cos), (index, sample)| {
            let phase = TAU * hz * index as f32 / RATE as f32;
            (sin + sample * phase.sin(), cos + sample * phase.cos())
        });
    2.0 * sin.hypot(cos) / samples.len() as f32
}

fn run(
    minter_router: &str,
    joiner_router: &str,
    source_secs: usize,
    scenario: impl FnOnce(&Homes) -> Result<(), String>,
) {
    run_homes(minter_router, joiner_router, source_secs, |homes| {
        scenario(homes)?;
        homes.assert_codes_stay_private()
    });
}

fn run_homes(
    minter_router: &str,
    joiner_router: &str,
    source_secs: usize,
    scenario: impl FnOnce(&Homes) -> Result<(), String>,
) {
    let outcome = Homes::start(minter_router, joiner_router, source_secs).and_then(|mut homes| {
        let outcome = homes
            .assert_isolated()
            .and_then(|()| scenario(&homes))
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
        for (home, hz) in [("minter", MINTER_HZ), ("joiner", JOINER_HZ)] {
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
                "--add-host",
                "stun.cloudflare.com:198.51.100.5",
                "--add-host",
                "stun.l.google.com:198.51.100.5",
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
        let connects = |home: &str, address: &str| {
            let dial = format!("ip netns exec {home} timeout 1 bash -c '</dev/tcp/{address}/9'");
            self.exec(&["bash", "-c", &dial]).is_ok()
        };
        if !connects("joiner", "10.12.0.2") {
            return Err("the joiner's test listener is not running".to_owned());
        }
        for address in ["10.12.0.2", "198.51.100.112"] {
            if connects("minter", address) {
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
            .map(|code| payload(&code))
            .collect()
    }

    fn assert_codes_stay_private(&self) -> Result<(), String> {
        let codes = self.sent_codes();
        if codes.len() != 2 {
            return Err("both codes must have been exchanged".to_owned());
        }
        for home in ["minter", "joiner"] {
            let output = fs::read_to_string(self.file(home, "output")).unwrap_or_default();
            assert_private(home, &(self.log(home)? + &output), &codes)?;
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
            let sink = homes.file(home, "sink.wav");
            inspect_peer_audio(&sink).map_err(|_| format!("{home} heard no valid audio"))?;
            let (own, other) = if home == "minter" {
                (MINTER_HZ, JOINER_HZ)
            } else {
                (JOINER_HZ, MINTER_HZ)
            };
            if !ends_with_steady_tone(&sink, other, own)? {
                return Err(format!("{home} did not steadily hear the other person"));
            }
        }
        if homes.file("minter", "link").exists() || homes.file("joiner", "reply").exists() {
            return Err("a published code was left behind".to_owned());
        }
        Ok(())
    }
}
