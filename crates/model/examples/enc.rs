use memento_embedding::*;
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let mut c = ModelConfig::new(&a[1], std::env::var("MEMENTO_ORT_LIBRARY").unwrap());
    c.ort_prepack = a[2] == "1"; c.background_text_threads = a[3].parse().unwrap(); c.query_text_threads = 1;
    let t = std::time::Instant::now();
    let m = EmbeddingModel::load(c).unwrap();
    println!("load {:?}", t.elapsed());
    let rss = || std::fs::read_to_string("/proc/self/status").unwrap().lines().filter(|l| l.starts_with("RssAnon")).collect::<String>();
    let base = "The delivery of messages from the laptop waits until the next hook starts another upload, so the last answer of a run can stay behind. ";
    let mut sum = 0f64;
    for n in [60usize, 350, 1000, 3000] {
        let text: String = base.chars().cycle().take(n).collect();
        let mut v = Vec::new();
        for i in 0..7 { let s = format!("{i} {text}"); let t = std::time::Instant::now(); let e = m.background().encode_document(&s, None).unwrap(); v.push(t.elapsed().as_millis()); sum += e.iter().take(5).map(|x| *x as f64).sum::<f64>(); if i == 0 { print!("e0 {:?} ", &e[..3]); } }
        v.sort(); println!("chars {n} median {} ms min {} ms", v[3], v[0]);
    }
    println!("{} check {sum:.9}", rss());
}
