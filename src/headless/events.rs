use std::io;
use std::time::Instant;

pub(crate) struct EventWriter<W: io::Write> {
    start: Instant,
    out: W,
}

impl<W: io::Write> EventWriter<W> {
    pub(crate) fn new(start: Instant, out: W) -> Self {
        Self { start, out }
    }

    pub(crate) fn link_minted(&mut self, now: Instant) -> io::Result<()> {
        writeln!(
            self.out,
            "{{\"event\":\"link_minted\",\"t\":{}}}",
            self.millis(now)
        )
    }

    pub(crate) fn seat_assigned(&mut self, now: Instant, seat: u8) -> io::Result<()> {
        writeln!(
            self.out,
            "{{\"event\":\"seat_assigned\",\"t\":{},\"seat\":{seat}}}",
            self.millis(now)
        )
    }

    pub(crate) fn peer_connected(&mut self, now: Instant) -> io::Result<()> {
        writeln!(
            self.out,
            "{{\"event\":\"peer_connected\",\"t\":{}}}",
            self.millis(now)
        )
    }

    pub(crate) fn peer_lost(&mut self, now: Instant) -> io::Result<()> {
        writeln!(
            self.out,
            "{{\"event\":\"peer_lost\",\"t\":{}}}",
            self.millis(now)
        )
    }

    pub(crate) fn peer_muted(&mut self, now: Instant, muted: bool) -> io::Result<()> {
        writeln!(
            self.out,
            "{{\"event\":\"peer_muted\",\"t\":{},\"muted\":{muted}}}",
            self.millis(now)
        )
    }

    pub(crate) fn stats(
        &mut self,
        now: Instant,
        underruns: u64,
        outbound_overflows: u64,
        playout_overflows: u64,
        malformed: u64,
        stale: u64,
    ) -> io::Result<()> {
        writeln!(
            self.out,
            "{{\"event\":\"stats\",\"t\":{},\"underruns\":{underruns},\"outbound_overflows\":{outbound_overflows},\"playout_overflows\":{playout_overflows},\"malformed\":{malformed},\"stale\":{stale}}}",
            self.millis(now)
        )
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }

    #[cfg(test)]
    pub(crate) fn into_inner(self) -> W {
        self.out
    }

    fn millis(&self, now: Instant) -> u128 {
        now.duration_since(self.start).as_millis()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[derive(Default)]
    struct RecordingWriter {
        bytes: Vec<u8>,
        flushes: usize,
    }

    impl io::Write for RecordingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    // A strict test-only parser for the writer's flat objects: string keys, and
    // values that are strings, unsigned integers, or booleans.
    fn parse_json_object(text: &str) -> Vec<(String, String)> {
        fn parse_string(rest: &str) -> (String, &str) {
            let rest = rest.strip_prefix('"').expect("expected opening quote");
            let end = rest.find('"').expect("unterminated string");
            assert!(!rest[..end].contains('\\'), "schema needs no escapes");
            (rest[..end].to_string(), &rest[end + 1..])
        }

        let mut rest = text.strip_prefix('{').expect("expected {");
        let mut pairs = Vec::new();
        loop {
            let (key, after_key) = parse_string(rest);
            rest = after_key.strip_prefix(':').expect("expected :");
            let value_len = rest
                .find([',', '}'])
                .expect("unterminated value before , or }");
            let value = &rest[..value_len];
            assert!(
                value == "true"
                    || value == "false"
                    || (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
                    || (value.starts_with('"') && value.ends_with('"') && value.len() >= 2),
                "invalid value {value:?}"
            );
            pairs.push((key, value.to_string()));
            let (sep, after) = rest[value_len..].split_at(1);
            rest = after;
            match sep {
                "," => {}
                "}" => break,
                _ => unreachable!(),
            }
        }
        assert!(rest.is_empty(), "trailing bytes after object: {rest:?}");
        pairs
    }

    fn assert_json_line(line: &[u8]) {
        assert!(line.ends_with(b"\n"), "line not newline-terminated");
        let text = std::str::from_utf8(&line[..line.len() - 1]).unwrap();
        let pairs = parse_json_object(text);
        assert_eq!(pairs[0].0, "event", "first key must be event");
        assert!(
            pairs.iter().any(|(key, value)| key == "t"
                && !value.is_empty()
                && value.bytes().all(|b| b.is_ascii_digit())),
            "missing integer t"
        );
    }

    #[test]
    fn direct_link_lines_are_byte_exact_and_ordered() {
        let start = Instant::now();
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            writer
                .link_minted(start + Duration::from_millis(7))
                .unwrap();
            writer
                .seat_assigned(start + Duration::from_millis(11), 0)
                .unwrap();
            writer
                .peer_connected(start + Duration::from_millis(11))
                .unwrap();
        }
        assert_eq!(
            buf,
            b"{\"event\":\"link_minted\",\"t\":7}\n\
              {\"event\":\"seat_assigned\",\"t\":11,\"seat\":0}\n\
              {\"event\":\"peer_connected\",\"t\":11}\n"
        );
    }

    #[test]
    fn peer_connected_line_is_byte_exact() {
        let start = Instant::now();
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            writer.peer_connected(start).unwrap();
        }
        assert_eq!(buf, b"{\"event\":\"peer_connected\",\"t\":0}\n");
    }

    #[test]
    fn peer_lost_line_is_byte_exact() {
        let start = Instant::now();
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            writer.peer_lost(start).unwrap();
        }
        assert_eq!(buf, b"{\"event\":\"peer_lost\",\"t\":0}\n");
    }

    #[test]
    fn peer_muted_line_is_byte_exact() {
        let start = Instant::now();
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            writer.peer_muted(start, true).unwrap();
            writer.peer_muted(start, false).unwrap();
        }
        assert_eq!(
            buf,
            b"{\"event\":\"peer_muted\",\"t\":0,\"muted\":true}\n\
              {\"event\":\"peer_muted\",\"t\":0,\"muted\":false}\n"
        );
    }

    #[test]
    fn stats_line_is_byte_exact() {
        let start = Instant::now();
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            writer.stats(start, 1, 2, 3, 4, 5).unwrap();
        }
        assert_eq!(
            buf,
            b"{\"event\":\"stats\",\"t\":0,\"underruns\":1,\"outbound_overflows\":2,\
              \"playout_overflows\":3,\"malformed\":4,\"stale\":5}\n"
        );
    }

    #[test]
    fn timestamp_is_elapsed_millis_from_injected_instant() {
        let start = Instant::now();
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            writer
                .peer_connected(start + Duration::from_millis(1234))
                .unwrap();
        }
        assert_eq!(buf, b"{\"event\":\"peer_connected\",\"t\":1234}\n");
    }

    #[test]
    fn every_line_is_a_parseable_json_object() {
        let start = Instant::now();
        let mut buf = Vec::new();
        {
            let mut writer = EventWriter::new(start, &mut buf);
            writer.link_minted(start).unwrap();
            writer.seat_assigned(start, 1).unwrap();
            writer.peer_connected(start).unwrap();
            writer.peer_lost(start).unwrap();
            writer.peer_muted(start, true).unwrap();
            writer.stats(start, 1, 2, 3, 4, 5).unwrap();
        }
        let lines: Vec<&[u8]> = buf.split_inclusive(|&b| b == b'\n').collect();
        assert_eq!(lines.len(), 6);
        for line in lines {
            assert_json_line(line);
        }
    }

    #[test]
    fn writing_does_not_flush_but_flush_writes_through() {
        let start = Instant::now();
        let mut rec = RecordingWriter::default();
        {
            let mut writer = EventWriter::new(start, &mut rec);
            writer.peer_connected(start).unwrap();
        }
        assert_eq!(rec.flushes, 0);

        let mut rec = RecordingWriter::default();
        {
            let mut writer = EventWriter::new(start, &mut rec);
            writer.peer_connected(start).unwrap();
            writer.flush().unwrap();
            writer.flush().unwrap();
        }
        assert_eq!(rec.flushes, 2);
    }
}
