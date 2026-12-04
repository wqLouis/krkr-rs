//! The recorded-answer file format shared by the matrix and the surveys.
//!
//! A recording holds one line per case: the case name, whether the recorded
//! answer is a target, and the answer itself. The body is in case order, so a
//! review shows exactly which answer changed. A SHA-256 digest over the header
//! fields and the body makes a truncated, reordered or hand-edited file a
//! harness fault rather than a comparison against a changed target.

use std::fmt::Write as _;

/// The first line every recording starts with.
pub const MAGIC: &str = "# differential answer recording";

/// One recorded answer.
#[derive(Clone)]
pub struct Answer {
    /// The case's name, as the matrix names it.
    pub name: String,
    /// Whether the answer is a target the Rust side must match.
    ///
    /// A false value says the answer is only available on the compiled side;
    /// such a case is reported, never silently compared or skipped.
    pub target: bool,
    /// The one-line outcome, before control characters are escaped.
    pub text: String,
}

/// A parsed, verified recording.
pub struct Recording {
    /// The instrument that generated it.
    pub generator: String,
    /// The commit identified by the recording.
    pub commit: String,
    /// The worktree state at recording time.
    pub worktree: String,
    /// The number of answers in the body.
    pub count: usize,
    /// The digest from the header.
    pub digest: String,
    /// The answers, in recorded order.
    pub answers: Vec<Answer>,
}

impl Recording {
    /// Writes a recording with a digest over its header fields and body.
    pub fn encode(
        generator: &str,
        commit: &str,
        worktree: &str,
        answers: &[Answer],
    ) -> Result<String, String> {
        validate_field(generator, "generator")?;
        validate_field(commit, "commit")?;
        validate_field(worktree, "worktree")?;
        let mut body = String::new();
        for answer in answers {
            validate_field(&answer.name, "a case name")?;
            let kind = if answer.target {
                "answer"
            } else {
                "engine-only"
            };
            let _ = writeln!(
                body,
                "{}\t{}\t{}",
                escape(&answer.name),
                kind,
                escape(&answer.text)
            );
        }
        let header = [
            String::from(MAGIC),
            format!("# generator: {generator}"),
            format!("# commit: {commit}"),
            format!("# worktree: {worktree}"),
            format!("# cases: {}", answers.len()),
            String::from("# digest:"),
            String::from("# body: case<TAB>answer|engine-only<TAB>outcome, one case per line"),
        ];
        let header_lines: Vec<&str> = header.iter().map(String::as_str).collect();
        let digest = sha256_hex(&canonical(&header_lines, &body))?;
        let mut text = String::new();
        for line in &header {
            if line == "# digest:" {
                let _ = writeln!(text, "# digest: sha256:{digest}");
            } else {
                let _ = writeln!(text, "{line}");
            }
        }
        text.push_str(&body);
        Ok(text)
    }

    /// Reads and verifies a recording made by `expected_generator`.
    pub fn read(text: &str, expected_generator: &str) -> Result<Self, String> {
        Self::parse(text, expected_generator, true)
    }

    /// Re-digests an edited recording without changing any answer.
    ///
    /// This exists so a hand-edited answer can be shown to the comparison as
    /// a deliberate negative control. It never runs the compiled side and it
    /// never rewrites an answer: the caller has already done that by hand.
    pub fn resign(text: &str, expected_generator: &str) -> Result<String, String> {
        let recording = Self::parse(text, expected_generator, false)?;
        Self::encode(
            &recording.generator,
            &recording.commit,
            &recording.worktree,
            &recording.answers,
        )
    }

    /// Parses a recording, checking the digest when asked to.
    fn parse(text: &str, expected_generator: &str, verify: bool) -> Result<Self, String> {
        let all: Vec<&str> = text.split('\n').collect();
        let first = all.first().ok_or("the recording is empty")?;
        if first.trim_end_matches('\r') != MAGIC {
            return Err(format!(
                "the recording starts with {first:?}, not {MAGIC:?}"
            ));
        }
        let body_start = all
            .iter()
            .position(|line| !line.starts_with('#'))
            .ok_or("the recording has no answer body")?;
        let mut generator = None;
        let mut commit = None;
        let mut worktree = None;
        let mut count = None;
        let mut digest = None;
        for line in &all[..body_start] {
            if line.ends_with('\r') {
                return Err("the recording has a carriage return".to_owned());
            }
            let (key, value) = match line[1..].trim_start().split_once(':') {
                Some(pair) => pair,
                None => continue,
            };
            let value = value.trim();
            let slot = match key {
                "generator" => &mut generator,
                "commit" => &mut commit,
                "worktree" => &mut worktree,
                "cases" => &mut count,
                "digest" => &mut digest,
                _ => continue,
            };
            if slot.is_some() {
                return Err(format!("the recording repeats the {key:?} header"));
            }
            *slot = Some(value.to_owned());
        }
        let generator = require_header("generator", generator.as_ref())?;
        let commit = require_header("commit", commit.as_ref())?;
        let worktree = require_header("worktree", worktree.as_ref())?;
        let count_text = require_header("cases", count.as_ref())?;
        let digest_text = require_header("digest", digest.as_ref())?;
        if generator != expected_generator {
            return Err(format!(
                "the recording was made by {generator:?}, not {expected_generator:?}"
            ));
        }
        let count = count_text
            .parse::<usize>()
            .map_err(|error| format!("the case count {count_text:?} is not a number: {error}"))?;
        let expected = digest_text
            .strip_prefix("sha256:")
            .ok_or_else(|| format!("the digest {digest_text:?} is not sha256:<hex>"))?;
        if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(format!("the digest {digest_text:?} is not 64 hex digits"));
        }
        let body = all[body_start..].join("\n");
        let actual = sha256_hex(&canonical(&all[..body_start], &body))?;
        if verify && expected != actual {
            return Err(format!(
                "the recording's digest is sha256:{expected} but its content hashes to sha256:{actual}; \
                 a partial or edited recording is never compared"
            ));
        }
        let mut answers = Vec::with_capacity(count);
        for line in body.lines() {
            let mut fields = line.split('\t');
            let name = unescape(fields.next().ok_or("an answer line has no case name")?)?;
            let kind = fields.next().ok_or("an answer line has no answer kind")?;
            let text = unescape(fields.next().ok_or("an answer line has no answer")?)?;
            if fields.next().is_some() {
                return Err(format!("the answer line for {name:?} has too many fields"));
            }
            let target = match kind {
                "answer" => true,
                "engine-only" => false,
                other => return Err(format!("the answer kind {other:?} for {name:?} is unknown")),
            };
            if answers.iter().any(|answer: &Answer| answer.name == name) {
                return Err(format!("the recording holds {name:?} twice"));
            }
            answers.push(Answer { name, target, text });
        }
        if answers.len() != count {
            return Err(format!(
                "the recording declares {count} case(s) but holds {}",
                answers.len()
            ));
        }
        Ok(Self {
            generator: generator.to_owned(),
            commit: commit.to_owned(),
            worktree: worktree.to_owned(),
            count,
            digest: digest_text.to_owned(),
            answers,
        })
    }

    /// The answer a case's Rust outcome is compared with.
    pub fn answer(&self, name: &str) -> Option<&Answer> {
        self.answers.iter().find(|answer| answer.name == name)
    }
}

/// Checks the digest, the parser and the deliberate re-signing path without
/// an engine or a corpus.
pub fn self_check() -> Result<String, String> {
    if sha256_hex(b"")? != "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855" {
        return Err("the recording digest is not SHA-256".to_owned());
    }
    let answers = [
        Answer {
            name: String::from("a"),
            target: true,
            text: String::from("ok|Integer|1"),
        },
        Answer {
            name: String::from("b"),
            target: true,
            text: String::from("ok|Integer|2"),
        },
    ];
    let text = Recording::encode("self-check", "0000000", "clean", &answers)?;
    if Recording::read(&text, "self-check")?.answers.len() != 2 {
        return Err("a recording did not round-trip".to_owned());
    }
    let edited = text.replacen("ok|Integer|1", "ok|Integer|3", 1);
    if Recording::read(&edited, "self-check").is_ok() {
        return Err("an edited answer passed the digest".to_owned());
    }
    let lines: Vec<&str> = text.lines().collect();
    let truncated = format!("{}\n", lines[..lines.len() - 1].join("\n"));
    if Recording::read(&truncated, "self-check").is_ok() {
        return Err("a truncated recording passed the digest".to_owned());
    }
    let resigned = Recording::resign(&edited, "self-check")?;
    let reparsed = Recording::read(&resigned, "self-check")?;
    if reparsed.answers[0].text != "ok|Integer|3" {
        return Err("re-signing changed an answer".to_owned());
    }
    Ok(String::from(
        "fixture format: SHA-256, round-trip, edit rejection, truncation rejection and re-signing pass",
    ))
}

/// Reads a header field that must be present.
fn require_header<'a>(name: &str, value: Option<&'a String>) -> Result<&'a str, String> {
    value
        .map(String::as_str)
        .ok_or_else(|| format!("the recording has no {name} header"))
}

/// The bytes a recording's digest covers.
///
/// The digest line itself carries the digest, so its value is excluded. Every
/// other header byte and every answer byte is covered.
fn canonical(header: &[&str], body: &str) -> Vec<u8> {
    let mut input = String::new();
    for line in header {
        if line.starts_with("# digest:") {
            input.push_str("# digest:\n");
        } else {
            input.push_str(line);
            input.push('\n');
        }
    }
    input.push_str(body);
    input.into_bytes()
}

/// Rejects a field that would break one line of the format.
fn validate_field(text: &str, what: &str) -> Result<(), String> {
    if text.is_empty() || text.chars().any(|character| character.is_control()) {
        return Err(format!(
            "{what} {text:?} is empty or has a control character"
        ));
    }
    Ok(())
}

/// Escapes one field so it stays on one line of text.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            character if character.is_control() => {
                let _ = write!(escaped, "\\u{:04x}", u32::from(character));
            }
            character => escaped.push(character),
        }
    }
    escaped
}

/// Reads the escaping `escape` writes.
fn unescape(text: &str) -> Result<String, String> {
    let mut plain = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            plain.push(character);
            continue;
        }
        match characters.next() {
            Some('\\') => plain.push('\\'),
            Some('t') => plain.push('\t'),
            Some('n') => plain.push('\n'),
            Some('r') => plain.push('\r'),
            Some('u') => {
                let mut value = 0u32;
                for _ in 0..4 {
                    let digit = characters
                        .next()
                        .and_then(|character| character.to_digit(16))
                        .ok_or_else(|| format!("a field has a bad \\u escape in {text:?}"))?;
                    value = value * 16 + digit;
                }
                let character = char::from_u32(value)
                    .ok_or_else(|| format!("a field has a bad \\u code in {text:?}"))?;
                plain.push(character);
            }
            Some(other) => {
                return Err(format!(
                    "a field has an unknown escape \\{other} in {text:?}"
                ));
            }
            None => return Err(format!("a field ends in an escape in {text:?}")),
        }
    }
    Ok(plain)
}

/// The SHA-256 of one recording's digest input.
fn sha256_hex(bytes: &[u8]) -> Result<String, String> {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let length = u64::try_from(bytes.len())
        .map_err(|error| format!("a recording of {} bytes is too long: {error}", bytes.len()))?
        .checked_mul(8)
        .ok_or("a recording is too long for a SHA-256 length field")?;
    let mut message = bytes.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&length.to_be_bytes());
    let mut state = [
        0x6a09e667u32,
        0xbb67ae85,
        0x3c6ef372,
        0xa54ff53a,
        0x510e527f,
        0x9b05688c,
        0x1f83d9ab,
        0x5be0cd19,
    ];
    for chunk in message.as_chunks::<64>().0 {
        let mut words = [0u32; 64];
        for (index, word) in words[..16].iter_mut().enumerate() {
            let offset = index * 4;
            *word = u32::from_be_bytes([
                chunk[offset],
                chunk[offset + 1],
                chunk[offset + 2],
                chunk[offset + 3],
            ]);
        }
        for index in 16..64 {
            let small0 = words[index - 15].rotate_right(7)
                ^ words[index - 15].rotate_right(18)
                ^ (words[index - 15] >> 3);
            let small1 = words[index - 2].rotate_right(17)
                ^ words[index - 2].rotate_right(19)
                ^ (words[index - 2] >> 10);
            words[index] = words[index - 16]
                .wrapping_add(small0)
                .wrapping_add(words[index - 7])
                .wrapping_add(small1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for (index, word) in words.iter().enumerate() {
            let big1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ ((!e) & g);
            let temporary1 = h
                .wrapping_add(big1)
                .wrapping_add(choice)
                .wrapping_add(K[index])
                .wrapping_add(*word);
            let big0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temporary2 = big0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temporary1);
            d = c;
            c = b;
            b = a;
            a = temporary1.wrapping_add(temporary2);
        }
        state = [
            state[0].wrapping_add(a),
            state[1].wrapping_add(b),
            state[2].wrapping_add(c),
            state[3].wrapping_add(d),
            state[4].wrapping_add(e),
            state[5].wrapping_add(f),
            state[6].wrapping_add(g),
            state[7].wrapping_add(h),
        ];
    }
    let mut digest = String::with_capacity(64);
    for word in state {
        let _ = write!(digest, "{word:08x}");
    }
    Ok(digest)
}
