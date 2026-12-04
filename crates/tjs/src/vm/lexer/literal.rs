//! The literal forms: strings, regular expressions and binary buffers.

use super::{Comment, Cursor, LexError};

/// How a string literal ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StringEnd {
    /// The closing delimiter.
    Delimiter,
    /// An embedded expression written `&expression;`.
    Ampersand,
    /// An embedded expression written `${expression}`.
    Dollar,
}

impl Cursor {
    /// The string literal that starts at the current position, appended into `out`.
    ///
    /// The cursor is at the opening delimiter; it is left after the literal.
    ///
    /// # Errors
    ///
    /// A literal that is not terminated is a [`LexError`].
    pub fn scan_string_into(
        &mut self,
        delimiter: u16,
        embeddable: bool,
        out: &mut Vec<u16>,
    ) -> Result<StringEnd, LexError> {
        if self.current().is_none() {
            return Err(self.unterminated_literal());
        }
        self.advance();
        self.scan_string_content_into(delimiter, embeddable, out)
    }

    /// The content of a string literal, with the escapes decoded, appended into `out`.
    ///
    /// The cursor is at the first code unit after the opening delimiter.
    ///
    /// # Errors
    ///
    /// A literal that is not terminated is a [`LexError`].
    pub fn scan_string_content_into(
        &mut self,
        delimiter: u16,
        embeddable: bool,
        out: &mut Vec<u16>,
    ) -> Result<StringEnd, LexError> {
        loop {
            let units = &self.text;
            let start = self.position;
            if start >= units.len() {
                return Err(self.unterminated_literal());
            }
            let backslash = u16::from(b'\\');
            let amp = u16::from(b'&');
            let dollar = u16::from(b'$');
            let skip = super::SKIP_CODE;
            let mut pos = start;
            if !self.has_skip && !embeddable {
                while pos < units.len() {
                    let u = units[pos];
                    if u == delimiter || u == backslash {
                        break;
                    }
                    pos += 1;
                }
            } else {
                while pos < units.len() {
                    let u = units[pos];
                    if u == delimiter
                        || u == backslash
                        || (self.has_skip && u == skip)
                        || (embeddable && (u == amp || u == dollar))
                    {
                        break;
                    }
                    pos += 1;
                }
            }
            if pos > start {
                out.extend_from_slice(&units[start..pos]);
                self.position = pos;
            }
            let Some(character) = self.current() else {
                return Err(self.unterminated_literal());
            };
            if self.has_skip && character == skip {
                self.advance();
                continue;
            }
            if character == backslash {
                // an escape
                if !self.advance() {
                    return Err(self.unterminated_literal());
                }
                let Some(escaped) = self.current() else {
                    return Err(self.unterminated_literal());
                };
                if escaped == u16::from(b'x') || escaped == u16::from(b'X') {
                    // a hexadecimal escape, at most four digits
                    if !self.advance() {
                        return Err(self.unterminated_literal());
                    }
                    let mut code: u32 = 0;
                    let mut digits = 0;
                    while digits < 4 {
                        let Some(digit) = self.current().and_then(hex_digit) else {
                            break;
                        };
                        code = code * 16 + u32::from(digit);
                        digits += 1;
                        if !self.advance() {
                            break;
                        }
                    }
                    if self.current().is_none() {
                        return Err(self.unterminated_literal());
                    }
                    // the escape is one code unit wide, so a value that does
                    // not fit keeps its low half
                    out.push(code as u16);
                } else if escaped == u16::from(b'0') {
                    // an octal escape
                    if !self.advance() {
                        return Err(self.unterminated_literal());
                    }
                    let mut code: u32 = 0;
                    while let Some(digit) = self.current().and_then(octal_digit) {
                        code = code * 8 + u32::from(digit);
                        if !self.advance() {
                            break;
                        }
                    }
                    if self.current().is_none() {
                        return Err(self.unterminated_literal());
                    }
                    out.push(code as u16);
                } else {
                    out.push(unescape(escaped));
                    self.advance();
                }
            } else if character == delimiter {
                // the closing delimiter, unless another literal follows
                if !self.advance() {
                    return Ok(StringEnd::Delimiter);
                }
                let next = self.skip_space_at(self.position());
                if self.unit_at(next) == Some(delimiter) {
                    self.move_to(next);
                    self.advance();
                } else {
                    return Ok(StringEnd::Delimiter);
                }
            } else if embeddable && character == amp {
                if !self.advance() {
                    return Err(self.unterminated_literal());
                }
                return Ok(StringEnd::Ampersand);
            } else if embeddable && character == dollar {
                // a dollar sign starts an embedded expression only when a
                // brace follows it
                let saved = self.position();
                if !self.advance() {
                    return Err(self.unterminated_literal());
                }
                if self.current() == Some(u16::from(b'{')) {
                    if !self.advance() {
                        return Err(self.unterminated_literal());
                    }
                    return Ok(StringEnd::Dollar);
                }
                self.move_to(saved);
                out.push(character);
                self.advance();
            }
        }
    }

    /// The regular expression literal that starts at the current position,
    /// written into `out`.
    ///
    /// The cursor is at the opening slash; it is left after the literal.
    /// The text is the internal form the regular expression compiler reads:
    /// the flags, then the pattern, between two slashes.
    ///
    /// # Errors
    ///
    /// A literal that is not terminated is a [`LexError`].
    pub fn scan_regexp_into(&mut self, out: &mut Vec<u16>) -> Result<(), LexError> {
        let pattern_start = out.len();
        let mut escaped = false;
        let slash = u16::from(b'/');
        let backslash = u16::from(b'\\');
        loop {
            if !self.has_skip && !escaped {
                let units = &self.text;
                let start = self.position;
                let mut pos = start;
                while pos < units.len() {
                    let u = units[pos];
                    if u == slash || u == backslash {
                        break;
                    }
                    pos += 1;
                }
                if pos > start {
                    out.extend_from_slice(&units[start..pos]);
                    self.position = pos;
                }
            }
            let Some(character) = self.current() else {
                out.truncate(pattern_start);
                return Err(self.unterminated_literal());
            };
            if character == backslash {
                out.push(character);
                escaped = !escaped;
            } else if character == slash && !escaped {
                // the closing slash, then the flags
                if !self.advance() {
                    // the text ended at the closing slash: the value is the
                    // pattern
                    return Ok(());
                }
                let mut flags = [0u16; 16];
                let mut flag_len = 0usize;
                let mut extra_flags: Option<Vec<u16>> = None;
                while let Some(flag) = self.current() {
                    if !(0x61..=0x7a).contains(&flag) {
                        break;
                    }
                    if let Some(ref mut extra) = extra_flags {
                        extra.push(flag);
                    } else if flag_len < flags.len() {
                        flags[flag_len] = flag;
                        flag_len += 1;
                    } else {
                        let mut v = Vec::with_capacity(flag_len + 4);
                        v.extend_from_slice(&flags);
                        v.push(flag);
                        extra_flags = Some(v);
                    }
                    if !self.advance() {
                        break;
                    }
                }
                let prefix_len = 3 + extra_flags.as_ref().map_or(flag_len, Vec::len);
                let pattern_len = out.len() - pattern_start;
                out.resize(pattern_start + prefix_len + pattern_len, 0);
                out.copy_within(
                    pattern_start..pattern_start + pattern_len,
                    pattern_start + prefix_len,
                );
                out[pattern_start] = slash;
                out[pattern_start + 1] = slash;
                let flag_slice = extra_flags.as_deref().unwrap_or(&flags[..flag_len]);
                out[pattern_start + 2..pattern_start + 2 + flag_slice.len()]
                    .copy_from_slice(flag_slice);
                out[pattern_start + 2 + flag_slice.len()] = slash;
                return Ok(());
            } else {
                escaped = false;
                out.push(character);
            }
            self.advance();
        }
    }

    /// The binary literal that starts at the current position, appended into `out`.
    ///
    /// The cursor is at the opening angle bracket; it is left after the
    /// literal. The literal holds the bytes between the angle bracket and
    /// the percent sign, written as hexadecimal digits.
    ///
    /// # Errors
    ///
    /// A literal that is not terminated is a [`LexError`].
    pub fn scan_octet_into(&mut self, out: &mut Vec<u8>) -> Result<(), LexError> {
        self.advance();
        self.advance();
        let start_len = out.len();
        let mut leading = true;
        let mut current: u8 = 0;
        loop {
            let Some(character) = self.current() else {
                out.truncate(start_len);
                return Err(self.unterminated_literal());
            };
            match self.skip_comment() {
                Comment::Skipped => continue,
                Comment::Ended => {
                    out.truncate(start_len);
                    return Err(self.unterminated_literal());
                }
                Comment::Unterminated => {
                    out.truncate(start_len);
                    return Err(LexError::UnterminatedComment {
                        position: self.position(),
                    });
                }
                Comment::Absent => {}
            }
            let next = self.position() + 1;
            if character == u16::from(b'%') && self.unit_at(next) == Some(u16::from(b'>')) {
                // the literal ends
                self.move_to(next);
                self.advance();
                if !leading {
                    out.push(current);
                }
                return Ok(());
            }
            if let Some(digit) = hex_digit(character) {
                if leading {
                    current = digit;
                    leading = false;
                } else {
                    current = (current << 4).wrapping_add(digit);
                    out.push(current);
                    leading = true;
                }
            }
            if !leading && character == u16::from(b',') {
                out.push(current);
                leading = true;
            }
            self.move_to(next);
        }
    }

    /// The error for a literal that is not terminated.
    fn unterminated_literal(&self) -> LexError {
        LexError::UnterminatedLiteral {
            position: self.position(),
        }
    }
}

/// The value of a hexadecimal digit.
fn hex_digit(unit: u16) -> Option<u8> {
    match unit {
        0x30..=0x39 => Some((unit - 0x30) as u8),
        0x41..=0x46 => Some((unit - 0x41 + 10) as u8),
        0x61..=0x66 => Some((unit - 0x61 + 10) as u8),
        _ => None,
    }
}

/// The value of an octal digit.
fn octal_digit(unit: u16) -> Option<u8> {
    match unit {
        0x30..=0x37 => Some((unit - 0x30) as u8),
        _ => None,
    }
}

/// The character an escape stands for.
fn unescape(unit: u16) -> u16 {
    match unit {
        0x61 => 0x07,
        0x62 => 0x08,
        0x66 => 0x00c,
        0x6e => 0x0a,
        0x72 => 0x0d,
        0x74 => 0x09,
        0x76 => 0x0b,
        other => other,
    }
}
