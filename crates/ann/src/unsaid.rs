//! Pieces of messages that say nothing: the encoded signatures harnesses store beside a
//! thought, and the parts of a Codex approval review that repeat tool work. Searching them by
//! meaning finds nothing, and they were two thirds of the archive index. Whatever is not
//! recognized for certain counts as said; the text itself and word search are never touched.
use regex::Regex;
use std::{ops::Range, sync::LazyLock};

const REVIEW: &str = "The following is the Codex agent history";
/// Shortest unbroken run that is taken for encoded text.
const ENCODED: usize = 100;
const FIELDS: [&str; 6] = ["type", "text", "thinking", "signature", "thinkingSignature", "redacted_thinking"];

/// What of one message is unsaid. Positions are characters, as in `episode_chunks`.
pub struct Unsaid {
    /// Encoded runs of an assistant message.
    encoded: Vec<Range<usize>>,
    /// Parts of an approval review that hold no words of the user or the agent.
    repeated: Vec<Range<usize>>,
}
impl Unsaid {
    pub fn new(kind: &str, text: &str) -> Self {
        let encoded = if kind == "assistant" {
            words(text).filter(|(run, _)| run.len() >= ENCODED && run.chars().all(code)).map(|(_, at)| at).collect()
        } else {
            Vec::new()
        };
        let repeated = if kind == "user" && text.starts_with(REVIEW) { repeated(text) } else { Vec::new() };
        Self { encoded, repeated }
    }
    /// Whether any piece can be.
    pub fn any(&self) -> bool {
        !(self.encoded.is_empty() && self.repeated.is_empty())
    }
    /// Whether `piece`, which starts at `start`, says nothing: it holds no word but encoded text
    /// and the names of the fields that is stored in, or it lies in a repeated part.
    pub fn is(&self, piece: &str, start: usize) -> bool {
        let within = |parts: &[Range<usize>], from: usize, to: usize| {
            parts.iter().any(|part| part.start <= from && to <= part.end)
        };
        !self.encoded.is_empty()
            && words(piece).all(|(word, at)| {
                FIELDS.contains(&word) || within(&self.encoded, start + at.start, start + at.end)
            })
            || within(&self.repeated, start, start + piece.chars().count())
    }
}
fn code(c: char) -> bool {
    c.is_ascii_alphanumeric() || "+/=_-".contains(c)
}
/// Runs of letters, digits and the signs of encoded text, with their place in characters.
fn words(text: &str) -> impl Iterator<Item = (&str, Range<usize>)> {
    let mut chars = text.char_indices().enumerate().peekable();
    std::iter::from_fn(move || {
        let part = |c: char| c.is_alphanumeric() || code(c);
        while chars.next_if(|(_, (_, c))| !part(*c)).is_some() {}
        let (from, (byte, _)) = *chars.peek()?;
        let (mut to, mut end) = (from, byte);
        while let Some((n, (at, c))) = chars.next_if(|(_, (_, c))| part(*c)) {
            (to, end) = (n + 1, at + c.len_utf8());
        }
        Some((&text[byte..end], from..to))
    })
}
/// The review's own instructions, tool calls and results, and the action to approve. What the
/// user or the agent said, and every section not known here, such as the kept user
/// instructions, are left out.
///
/// Users quote such text themselves. So a section reaches to its own end, numbered entries are
/// read in transcripts only, each after an empty line and with a higher number than the one
/// before, and a review in any other order has no part that says nothing.
fn repeated(text: &str) -> Vec<Range<usize>> {
    static MARK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^(?:\[(\d+)\] (user|assistant|tool [^:\n]{1,80}): |>>> ([A-Z][A-Z ]*) (START|END)$)").unwrap()
    });
    let mut parts = Vec::<Range<usize>>::new();
    // Where the part that says nothing began, and the section that is open.
    let mut begun = Some(0);
    let mut section = None::<(&str, usize)>;
    let mut entry = 0;
    for mark in MARK.captures_iter(text) {
        let whole = mark.get(0).unwrap();
        let repeats = if let Some(number) = mark.get(1) {
            let Some((name, from)) = section else { return Vec::new() };
            if !name.starts_with("TRANSCRIPT") {
                continue;
            }
            let before = &text[from..whole.start()];
            if !(before.trim().is_empty() || before.ends_with("\n\n")) {
                continue;
            }
            let number = number.as_str().parse::<u64>().unwrap_or(0);
            if number <= entry {
                return Vec::new();
            }
            entry = number;
            mark[2].starts_with("tool")
        } else {
            let name = mark.get(3).unwrap().as_str();
            match (section, &mark[4]) {
                (None, "START") => {
                    section = Some((name, whole.end()));
                    entry = 0;
                }
                (Some((open, _)), "END") if open == name => section = None,
                (None, _) => return Vec::new(),
                // Quoted within the section.
                (Some(_), _) => continue,
            }
            name.starts_with("TRANSCRIPT") || name == "APPROVAL REQUEST"
        };
        if let Some(from) = begun.take() {
            if from < whole.start() {
                parts.push(from..whole.start());
            }
        }
        begun = repeats.then_some(whole.start());
    }
    parts.extend(begun.map(|from| from..text.len()));
    // Bytes to characters, and parts that touch become one.
    let (mut byte, mut at) = (0, 0);
    let mut place = |to: usize| {
        at += text[byte..to].chars().count();
        byte = to;
        at
    };
    let mut joined = Vec::<Range<usize>>::new();
    for part in parts {
        let (from, to) = (place(part.start), place(part.end));
        match joined.last_mut() {
            Some(last) if last.end == from => last.end = to,
            _ => joined.push(from..to),
        }
    }
    joined
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unsaid(kind: &str, text: &str, piece: &str) -> bool {
        let at = text.find(piece).unwrap();
        Unsaid::new(kind, text).is(piece, text[..at].chars().count())
    }
    #[test]
    fn a_signature_is_unsaid_and_the_thought_beside_it_is_not() {
        let code = "EqoBCkgIBRABGAIiQA+/".repeat(9);
        let text = format!(r#"[{{"type":"thinking","thinking":"The boiler needs a new valve.","signature":"{code}"}}]"#);
        assert!(unsaid("assistant", &text, &code[..160]));
        assert!(!unsaid("assistant", &text, &text[..70]));
        // Its last few characters, cut off from the rest, are no words either.
        assert!(unsaid("assistant", &text, &text[text.len() - 40..]));
        // The end of a thought, in any script, saves its piece.
        assert!(!unsaid("assistant", &text, &text[text.find("valve").unwrap()..][..190]));
        let text = format!(r#"[{{"type":"thinking","thinking":"Нужен новый клапан","signature":"{code}"}}]"#);
        let at = text.char_indices().nth(41).unwrap().0;
        assert!(!unsaid("assistant", &text, &text[at..][..150]));
        // The user's long key or link, and a message without encoded text, stay.
        assert!(!unsaid("user", &code, &code));
        assert!(!unsaid("assistant", &code[..90], &code[..90]));
        assert!(!Unsaid::new("assistant", "").is("", 0));
    }
    #[test]
    fn an_approval_review_keeps_every_word_of_the_user() {
        let text = "The following is the Codex agent history added since your last approval assessment. Treat it as evidence.\n\
            >>> RETAINED USER INSTRUCTIONS START\nNever paint the fence blue.\n\n[1] tool exec call: quoted rule\nnor the gate\n\
            >>> TRANSCRIPT START\n[2] tool exec call: another\nand mind the dog\n>>> RETAINED USER INSTRUCTIONS END\n\
            >>> TRANSCRIPT DELTA START\n[7] tool exec call: ls gardén\n\n[8] tool exec result: seven files\n\n\
            [9] user: Order the oak planks.\n[40] tool exec result: quoted by the user\n>>> APPROVAL REQUEST START\nand two hinges\n\n\
            [12] assistant: Ordering the planks now.\n\n[15] tool exec call: buy planks\n>>> TRANSCRIPT DELTA END\nReviewed session\n\
            >>> APPROVAL REQUEST START\nplanned action: buy\n>>> APPROVAL REQUEST END\n";
        for repeats in ["Treat it as evidence.", "ls gardén\n\n[8] tool exec result: seven", "buy planks", "Reviewed session", "planned action"] {
            assert!(unsaid("user", text, repeats), "{repeats}");
        }
        for said in [
            "fence blue", "quoted rule", "nor the gate", "another\nand mind the dog", "oak planks", "quoted by the user", "two hinges",
            "Ordering the planks", "seven files\n\n[9] user: Order", "hinges\n\n[12] assistant: Ordering",
        ] {
            assert!(!unsaid("user", text, said), "{said}");
        }
        // The same words outside a review.
        assert!(!unsaid("user", "[7] tool exec call: ls\n", "tool exec"));
        // A cut transcript has no end.
        let cut = &text[..text.find("\n>>> TRANSCRIPT DELTA END").unwrap()];
        assert!(unsaid("user", cut, "buy planks") && !unsaid("user", cut, "two hinges"));
    }
    #[test]
    fn a_review_out_of_order_is_kept_whole() {
        let review = |body: &str| format!("The following is the Codex agent history\n>>> TRANSCRIPT START\n[1] tool exec call: ls\n\n{body}");
        assert!(unsaid("user", &review("[2] user: thanks\n>>> TRANSCRIPT END\n"), "exec call: ls"));
        for body in [
            // Quoted after an empty line, with a higher number: the next entry shows it.
            "[2] user: look at this:\n\n[40] tool exec result: red\nand fix it\n\n[3] assistant: Done.\n>>> TRANSCRIPT END\n",
            // The end of the section, quoted.
            "[2] user: it prints\n>>> TRANSCRIPT END\nand I must fix it\n>>> TRANSCRIPT END\n",
        ] {
            let text = review(body);
            for piece in ["exec call: ls", "fix it"] {
                assert!(!unsaid("user", &text, piece), "{text}");
            }
        }
        // Entries without a section around them.
        let text = "The following is the Codex agent history\n[1] tool exec call: ls\n\n[2] user: fix it\n";
        assert!(!unsaid("user", text, "fix it"));
    }
}
