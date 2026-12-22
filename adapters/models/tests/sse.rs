//! The event-stream parser gives the same events however the bytes are split (at every byte and in
//! random pieces), accepts every line ending and refuses events that are too large.

use reins_models::sse::{SseEvent, SseParser};

/// A stream with every feature the parser handles: named and unnamed events, multi-line data,
/// comments, ids, retry, a field without a value, non-ASCII text and a byte-order mark.
fn stream(newline: &str) -> String {
    let lines = [
        "\u{feff}: a comment first",
        "event: message_start",
        "data: {\"type\":\"message_start\"}",
        "",
        "event: content_block_delta",
        "id: 7",
        "data: {\"text\":\"h\u{e9}llo \u{1f600}\"}",
        "",
        ": keep-alive",
        "",
        "data:first",
        "data:  second, with a leading space",
        "data",
        "retry: 1500",
        "",
        "event: ping",
        "data: {}",
        "",
        "data: [DONE]",
        "",
    ];
    let mut text = lines.join(newline);
    text.push_str(newline);
    text
}

fn parse_in_pieces(bytes: &[u8], cuts: &[usize]) -> Vec<SseEvent> {
    let mut parser = SseParser::new();
    let mut events = Vec::new();
    let mut start = 0;
    for &cut in cuts.iter().chain(std::iter::once(&bytes.len())) {
        events.extend(parser.push(&bytes[start..cut]).unwrap());
        start = cut;
    }
    events.extend(parser.finish());
    events
}

/// A deterministic generator (SplitMix64), so every run checks the same splits.
struct Splits(u64);

impl Splits {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn cuts(&mut self, length: usize) -> Vec<usize> {
        let count = (self.next() % 12) as usize;
        let mut cuts: Vec<usize> = (0..count)
            .map(|_| (self.next() % (length as u64 + 1)) as usize)
            .collect();
        cuts.sort_unstable();
        cuts
    }
}

#[test]
fn every_split_gives_the_same_events() {
    for newline in ["\n", "\r\n", "\r"] {
        let text = stream(newline);
        let bytes = text.as_bytes();
        let whole = parse_in_pieces(bytes, &[]);
        assert_eq!(whole.len(), 5, "{newline:?}");
        assert_eq!(whole[0].kind(), "message_start");
        assert_eq!(whole[1].data, "{\"text\":\"h\u{e9}llo \u{1f600}\"}");
        assert_eq!(whole[1].id.as_deref(), Some("7"));
        assert_eq!(whole[2].kind(), "message");
        assert_eq!(whole[2].data, "first\n second, with a leading space\n");
        assert_eq!(whole[2].retry, Some(1500));
        assert_eq!(whole[3].kind(), "ping");
        assert_eq!(whole[4].data, "[DONE]");

        for cut in 0..=bytes.len() {
            assert_eq!(
                parse_in_pieces(bytes, &[cut]),
                whole,
                "{newline:?} cut at {cut}"
            );
        }
        for cut in 0..bytes.len() {
            assert_eq!(
                parse_in_pieces(bytes, &[cut, cut + 1]),
                whole,
                "{newline:?} single byte at {cut}"
            );
        }
        let byte_by_byte: Vec<usize> = (1..bytes.len()).collect();
        assert_eq!(parse_in_pieces(bytes, &byte_by_byte), whole, "{newline:?}");
        let mut splits = Splits(newline.len() as u64);
        for round in 0..500 {
            let cuts = splits.cuts(bytes.len());
            assert_eq!(
                parse_in_pieces(bytes, &cuts),
                whole,
                "{newline:?} round {round} cuts {cuts:?}"
            );
        }
    }
}

#[test]
fn mixed_line_endings_and_a_missing_final_blank_line() {
    let text = "event: a\r\ndata: 1\n\revent: b\rdata: 2\r\n\r\ndata: 3\n";
    let bytes = text.as_bytes();
    let whole = parse_in_pieces(bytes, &[]);
    let summary: Vec<(String, String)> = whole
        .iter()
        .map(|event| (event.kind().to_owned(), event.data.clone()))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("a".to_owned(), "1".to_owned()),
            ("b".to_owned(), "2".to_owned()),
            ("message".to_owned(), "3".to_owned()),
        ]
    );
    for cut in 0..=bytes.len() {
        assert_eq!(parse_in_pieces(bytes, &[cut]), whole, "cut at {cut}");
    }
}

#[test]
fn an_event_cut_off_mid_line_is_dropped() {
    let mut parser = SseParser::new();
    let events = parser.push(b"data: 1\n\ndata: {\"partial").unwrap();
    assert_eq!(events.len(), 1);
    assert!(parser.has_partial());
    assert_eq!(parser.finish(), None);
}

#[test]
fn oversized_events_are_refused() {
    let mut parser = SseParser::with_limit(64);
    let line = format!("data: {}\n", "x".repeat(100));
    assert!(parser.push(line.as_bytes()).is_err());
    let mut parser = SseParser::with_limit(64);
    let mut failed = false;
    for _ in 0..20 {
        if parser.push(b"data: xxxxxxxx\n").is_err() {
            failed = true;
            break;
        }
    }
    assert!(failed, "many data lines of one event count together");
}
