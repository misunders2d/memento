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
fn repeated(text: &str) -> Vec<Range<usize>> {
    static MARK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^(?:\[(\d+)\] (user|assistant|tool [^:\n]{1,80}): |>>> ([A-Z][A-Z ]*)$)").unwrap()
    });
    let mut parts = Vec::<Range<usize>>::new();
    let mut add = |from: usize, to: usize| match parts.last_mut() {
        Some(last) if last.end == from => last.end = to,
        _ if from < to => parts.push(from..to),
        _ => {}
    };
    let (mut byte, mut at) = (0, 0);
    let mut begun = Some(0);
    let mut entry = 0;
    for mark in MARK.captures_iter(text) {
        let (whole, number) = (mark.get(0).unwrap(), mark.get(1));
        let repeats = if let Some(number) = number {
            // Entries count upwards. Any other number is something quoted inside one.
            let number = number.as_str().parse::<u64>().unwrap_or(0);
            if number <= entry {
                continue;
            }
            entry = number;
            mark[2].starts_with("tool")
        } else {
            let known = ["TRANSCRIPT", "APPROVAL REQUEST"].iter().any(|name| mark[3].starts_with(name));
            entry = 0;
            known
        };
        at += text[byte..whole.start()].chars().count();
        byte = whole.start();
        if let Some(from) = begun.take() {
            add(from, at);
        }
        begun = repeats.then_some(at);
    }
    if let Some(from) = begun {
        add(from, at + text[byte..].chars().count());
    }
    parts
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
            >>> RETAINED USER INSTRUCTIONS START\nNever paint the fence blue.\n>>> RETAINED USER INSTRUCTIONS END\n\
            >>> TRANSCRIPT DELTA START\n[7] tool exec call: ls gardén\n[8] tool exec result: seven files\n\
            [9] user: Order the oak planks.\n[3] tool exec call: quoted by the user\n>>> not a heading\nand two hinges\n\
            [12] assistant: Ordering the planks now.\n>>> TRANSCRIPT DELTA END\nReviewed session\n\
            >>> APPROVAL REQUEST START\nplanned action: buy\n>>> APPROVAL REQUEST END\n";
        for repeats in ["Treat it as evidence.", "ls gardén\n[8] tool exec result: seven", "Reviewed session", "planned action"] {
            assert!(unsaid("user", text, repeats), "{repeats}");
        }
        for said in ["fence blue", "oak planks", "quoted by the user", "two hinges", "Ordering the planks", "seven files\n[9] user: Order", "hinges\n[12] assistant: Ordering"] {
            assert!(!unsaid("user", text, said), "{said}");
        }
        // The same words outside a review.
        assert!(!unsaid("user", "[7] tool exec call: ls\n", "tool exec"));
    }
}
