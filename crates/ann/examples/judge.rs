//! judge DATA_DIR COUNT : how the rule for pieces that say nothing decides on random stored pieces. Prints kinds, reasons and counts, no text.
use memento_ann::unsaid::Unsaid;
use memento_core::{CharSpan, Store};
use rusqlite::{OptionalExtension, params};
use std::collections::BTreeMap;
fn runs(text: &str) -> Vec<&str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || "+/=_-".contains(c))).filter(|r| r.len() >= 100).collect()
}
/// What an encoded run looks like.
fn looks(run: &str) -> &'static str {
    let words = run.split(|c: char| !c.is_ascii_alphabetic()).filter(|w| w.len() >= 4 && w.chars().all(|c| c.is_ascii_lowercase())).count();
    let mixed = run.as_bytes().windows(2).filter(|w| w[0].is_ascii_lowercase() && (w[1].is_ascii_uppercase() || w[1].is_ascii_digit())).count() * 100 / run.len();
    if words * 25 >= run.len() / 4 && mixed < 5 { "WORDS" }
    else if run.chars().all(|c| c.is_ascii_hexdigit()) { "hex" }
    else if run.chars().collect::<std::collections::BTreeSet<_>>().len() < 12 { "few signs repeated" }
    else if mixed >= 8 { "base64" } else { "other" }
}
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let store = Store::open(std::path::Path::new(&a[1])).unwrap();
    let count: i64 = a[2].parse().unwrap();
    let mut totals = BTreeMap::<String, usize>::new();
    let mut shown = 0;
    let mut odd = 0;
    store.read(|tx| {
        let top: i64 = tx.sql().query_row("SELECT max(seq) FROM vector_items", [], |r| r.get(0))?;
        // A fixed walk over the whole range, the same in every run.
        let (mut at, step) = (7_919_i64, (top as f64 * 0.618_033_988_7) as i64 | 1);
        for _ in 0..count {
            at = (at + step) % top;
            let Some((target, id, start, end)) = tx.sql().prepare_cached("SELECT i.target,c.episode_id,c.start,c.end FROM vector_items i JOIN episode_chunks c ON c.id=i.target WHERE i.seq=? AND i.kind='episode'")?
                .query_row(params![at], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?))).optional()? else { continue };
            let _ = target;
            *totals.entry("looked at".into()).or_default() += 1;
            let (kind, source): (String, String) = tx.sql().query_row("SELECT kind,source FROM episodes WHERE id=?", [&id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let Some(text) = tx.original_text(&id)? else { continue };
            let unsaid = Unsaid::new(&kind, &text);
            let piece = CharSpan { start: start as usize, end: end as usize }.slice(&text)?;
            if !unsaid.any() || !unsaid.is(&piece, start as usize) { *totals.entry(format!("kept: {kind}")).or_default() += 1; continue }
            let agent = source.rsplit(':').next().unwrap_or("").to_owned();
            // The run may begin or end outside the piece, so look at the message around it.
            let before: String = text.chars().skip((start as usize).saturating_sub(120)).take(end as usize - start as usize + 240).collect();
            let reason = if kind == "user" {
                let (calls, results, users) = (piece.matches("] tool ").count() , piece.contains(" result: "), piece.contains("] user: ") || piece.contains("] assistant: "));
                format!("approval review, {}{}", if users { "HOLDS A USER OR AGENT ENTRY MARK" } else if results { "tool result" } else if calls > 0 { "tool call" } else { "inside a tool entry or the review's own text" }, "")
            } else {
                let field = if text.contains("\"signature\"") || text.contains("thinkingSignature") { "message with a signature field" } else if text.contains("redacted_thinking") { "message with hidden thinking" } else { "NO SIGNATURE FIELD" };
                let seen = runs(&before);
                let look = if seen.iter().any(|r| looks(r) == "WORDS") { "WORDS" } else { seen.first().map_or("end of a run", |r| looks(r)) };
                if field == "NO SIGNATURE FIELD" || look == "WORDS" { odd += 1 }
                format!("{field}, {look}")
            };
            *totals.entry("removed".into()).or_default() += 1;
            *totals.entry(format!("removed: {kind}, {reason}")).or_default() += 1;
            if shown < 30 { shown += 1; println!("{shown:2}. {kind}, {agent}, {} characters: {reason}", end - start) }
        }
        Ok(())
    }).unwrap();
    println!();
    for (name, n) in totals { println!("{n:7}  {name}") }
    println!("{odd} to look at");
}
