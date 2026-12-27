//! Rendering agent output into the pane, and the sanitizing that keeps the pane
//! a transcript: everything an agent or adapter prints goes through
//! [`sanitize`], which removes escape sequences and control characters, so
//! agent text can never drive the terminal the pane is displayed in.

/// Removes every terminal control from `text`: C0 and C1 control characters
/// except newline and tab, ANSI escape sequences (CSI, OSC, DCS and the
/// two-character sequences), and the Unicode bidi and zero-width controls that
/// could reorder or disguise what a line says. Newlines survive as `\n`.
pub(crate) fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\n' | '\t' => out.push(ch),
            '\r' => {
                // A CRLF pair is one newline; a lone CR would move the cursor.
                if chars.peek() == Some(&'\n') {
                    chars.next();
                    out.push('\n');
                }
            }
            '\x1b' => skip_escape(&mut chars),
            '\u{9b}' => skip_csi(&mut chars),
            '\u{200b}' | '\u{200e}' | '\u{200f}' => {}
            other if is_control(other) => {}
            other => out.push(other),
        }
    }
    out
}

/// Whether `ch` is dropped from the transcript: every control character, plus
/// the format characters that carry no text (zero-width spaces and marks,
/// bidi embeddings and overrides, line and paragraph separators).
fn is_control(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{202a}'..='\u{202e}'
                | '\u{2028}'..='\u{2029}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}'
        )
}

/// Consumes an escape sequence after the ESC has been read.
fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek().copied() {
        Some('[') => {
            chars.next();
            skip_csi(chars);
        }
        // OSC, DCS, PM, APC, SOS: a string terminated by ST or BEL.
        Some(']' | 'P' | '^' | '_' | 'X') => {
            chars.next();
            while let Some(ch) = chars.next() {
                match ch {
                    '\x07' => break,
                    '\x1b' => {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
        // ESC, optional intermediates (0x20..=0x2f, as in `ESC ( B`), one final
        // byte (`ESC 7` is the sequence with no intermediate); a sequence cut
        // short at the end of the text ends there.
        _ => {
            while chars
                .peek()
                .is_some_and(|ch| ('\x20'..='\x2f').contains(ch))
            {
                chars.next();
            }
            chars.next();
        }
    }
}

/// Consumes CSI parameters, intermediates, and the final byte.
fn skip_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(&ch) = chars.peek() {
        if ('\x30'..='\x3f').contains(&ch) || ('\x20'..='\x2f').contains(&ch) {
            chars.next();
        } else {
            break;
        }
    }
    // The final byte (0x40..=0x7e); anything else ends the sequence too.
    chars.next();
}

/// Truncates `text` to `max_chars` characters for a one-line label.
pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().nth(max_chars).is_some() {
        out.push('…');
    }
    out
}

/// Collapses `text` into one line for a summary: newlines become spaces.
pub(crate) fn one_line(text: &str) -> String {
    let clean = sanitize(text);
    clean.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A plain-text transcript of the agent's turn, written to the pane. Every
/// piece of text goes through [`sanitize`]; the markers are Orbix's own and
/// deliberately unlike any agent's terminal UI, so the pane never looks like
/// a dialog the detection manifests know.
#[derive(Debug)]
pub(crate) struct Transcript<W: std::io::Write> {
    out: W,
    /// Whether the cursor sits at the start of a line.
    at_line_start: bool,
    /// Titles of the tool calls of the current turn, by id.
    tools: std::collections::HashMap<String, String>,
}

impl<W: std::io::Write> Transcript<W> {
    pub(crate) fn new(out: W) -> Self {
        Self {
            out,
            at_line_start: true,
            tools: std::collections::HashMap::new(),
        }
    }

    fn write(&mut self, text: &str) {
        let _ = self.out.write_all(text.as_bytes());
        self.at_line_start = text.ends_with('\n');
    }

    /// Ends the current line if text is already on it.
    fn break_line(&mut self) {
        if !self.at_line_start {
            self.write("\n");
        }
    }

    /// One line of Orbix's own, set off from the agent's words.
    pub(crate) fn note(&mut self, text: &str) {
        self.break_line();
        self.write(&format!("· {}\n", one_line(text)));
    }

    pub(crate) fn error(&mut self, text: &str) {
        self.break_line();
        self.write(&format!("✗ {}\n", one_line(text)));
    }

    /// The prompt as submitted, continuation lines indented under it.
    pub(crate) fn prompt(&mut self, text: &str) {
        self.break_line();
        let clean = sanitize(text);
        let mut lines = clean.lines();
        if let Some(first) = lines.next() {
            self.write(&format!("▸ {first}\n"));
        }
        for line in lines {
            self.write(&format!("  {line}\n"));
        }
    }

    /// A chunk of the agent's answer, as it arrives.
    pub(crate) fn text(&mut self, chunk: &str) {
        self.write(&sanitize(chunk));
    }

    /// A chunk of the agent's reasoning, each line set off with a tilde.
    pub(crate) fn thought(&mut self, chunk: &str) {
        for (index, line) in sanitize(chunk).split_inclusive('\n').enumerate() {
            let at_start = index == 0 && self.at_line_start;
            if at_start || (index > 0 && line != "\n") {
                self.write("~ ");
            }
            self.write(line);
        }
    }

    /// A tool call: one line when it starts, its outcome when it ends.
    pub(crate) fn tool(&mut self, id: &str, title: &str, status: ToolStatusRender) {
        self.break_line();
        let title = one_line(title);
        let known = {
            let entry = self
                .tools
                .entry(id.to_owned())
                .or_insert_with(|| title.clone());
            if !title.is_empty() {
                *entry = title;
            }
            entry.clone()
        };
        let marker = match status {
            ToolStatusRender::Pending => "•",
            ToolStatusRender::Running => "•",
            ToolStatusRender::Completed => "✓",
            ToolStatusRender::Failed => "✗",
        };
        self.write(&format!("{marker} {known}\n"));
    }

    /// The permission request the agent is waiting on, with its options.
    pub(crate) fn permission(&mut self, title: &str, options: &[(usize, &str)]) {
        self.break_line();
        self.write(&format!("⚠ permission requested: {}\n", one_line(title)));
        for (index, label) in options {
            self.write(&format!("  {index}. {}\n", one_line(label)));
        }
    }

    pub(crate) fn answered(&mut self, label: &str) {
        self.write(&format!("→ answered: {}\n", one_line(label)));
    }

    /// Ends the turn: the stop reason when it is not a normal end, then a gap.
    pub(crate) fn turn_end(&mut self, stop_reason: &str) {
        self.break_line();
        if !matches!(stop_reason, "end_turn" | "success") {
            self.write(&format!("· stopped: {}\n", one_line(stop_reason)));
        }
        self.tools.clear();
        self.write("\n");
    }

    /// A line the adapter printed on stderr.
    pub(crate) fn stderr(&mut self, line: &str) {
        let line = one_line(line);
        if !line.is_empty() {
            self.write(&format!("| {line}\n"));
        }
    }

    pub(crate) fn flush(&mut self) {
        let _ = self.out.flush();
    }
}

/// How a tool call is shown, from the protocol's status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolStatusRender {
    Pending,
    Running,
    Completed,
    Failed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_escape_sequences_and_keeps_text() {
        assert_eq!(sanitize("\x1b[31mred\x1b[0m"), "red");
        assert_eq!(sanitize("\x1b]0;title\x07after"), "after");
        assert_eq!(
            sanitize("\x1b]8;;https://x\x1b\\link\x1b]8;;\x1b\\"),
            "link"
        );
        assert_eq!(sanitize("\x1bP+q544e\x1b\\ok"), "ok");
        assert_eq!(sanitize("a\x1b[2Jb\x1b(Hc"), "abc");
        assert_eq!(sanitize("\x1b7save\x1b8restore"), "saverestore");
        assert_eq!(sanitize("csi\u{9b}31m\x1b[0m"), "csi");
        assert_eq!(sanitize("cut\x1b"), "cut");
        assert_eq!(sanitize("cut\x1b("), "cut");
    }

    #[test]
    fn strips_control_characters_but_keeps_newlines_and_tabs() {
        // A lone CR is dropped rather than moved or turned into a newline.
        assert_eq!(sanitize("a\r\nb\rc\nd"), "a\nbc\nd");
        assert_eq!(sanitize("tab\there"), "tab\there");
        assert_eq!(sanitize("back\x08space"), "backspace");
        assert_eq!(
            sanitize("bell\x07 nul\0 del\x7f c1\u{85}x"),
            "bell nul del c1x"
        );
        assert_eq!(sanitize("\u{202e}reversed\u{202c}"), "reversed");
        assert_eq!(sanitize("zero\u{200b}width\u{feff}"), "zerowidth");
        assert_eq!(sanitize("line\u{2028}sep"), "linesep");
    }

    #[test]
    fn helpers_shape_labels() {
        assert_eq!(truncate_chars("abcdef", 3), "abc…");
        assert_eq!(truncate_chars("abc", 3), "abc");
        assert_eq!(one_line("  a\n b\x1b[1m\t c "), "a b c");
    }

    #[test]
    fn transcript_renders_a_turn_without_control_characters() {
        let mut out = Vec::new();
        {
            let mut transcript = Transcript::new(&mut out);
            transcript.note("claude over acp, session s1");
            transcript.prompt("fix the \x1b[31mbug\nand the other one");
            transcript.text("Sure,\nI will ");
            transcript.tool("t1", "Read(src/\x1b[2Jlib.rs)", ToolStatusRender::Running);
            transcript.tool("t1", "", ToolStatusRender::Completed);
            transcript.thought("thinking\nmore\n");
            transcript.permission("Bash(rm -rf /)", &[(1, "Allow once"), (2, "Reject")]);
            transcript.answered("Reject");
            transcript.stderr("adapter: warning\x1b[0m\n");
            transcript.turn_end("end_turn");
            transcript.tool("t2", "Write(a)", ToolStatusRender::Failed);
            transcript.turn_end("cancelled");
            transcript.error("boom");
            transcript.flush();
        }
        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                "· claude over acp, session s1\n",
                "▸ fix the bug\n",
                "  and the other one\n",
                "Sure,\n",
                "I will \n",
                "• Read(src/lib.rs)\n",
                "✓ Read(src/lib.rs)\n",
                "~ thinking\n",
                "~ more\n",
                "⚠ permission requested: Bash(rm -rf /)\n",
                "  1. Allow once\n",
                "  2. Reject\n",
                "→ answered: Reject\n",
                "| adapter: warning\n",
                "\n",
                "✗ Write(a)\n",
                "· stopped: cancelled\n",
                "\n",
                "✗ boom\n",
            )
        );
    }
}
