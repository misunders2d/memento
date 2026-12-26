use memento_ann::*; use memento_core::*; use std::{sync::{Arc, atomic::AtomicBool}, time::{Duration, Instant}};
fn io() -> (u64, u64) { let s = std::fs::read_to_string("/proc/self/stat").unwrap(); let f: Vec<_> = s.rsplit(')').next().unwrap().split_whitespace().map(str::to_owned).collect();
 let b = std::fs::read_to_string("/proc/self/io").unwrap().lines().find(|l| l.starts_with("read_bytes")).unwrap()[12..].trim().parse().unwrap(); (f[9].parse().unwrap(), b) }
fn main() { let a: Vec<String> = std::env::args().collect(); let store: Arc<Store> = Store::open(std::path::PathBuf::from(&a[1])).unwrap().into();
 let sig = store.read(|t| Ok(t.sql().query_row("SELECT model_id,revision,dimensions,text_encoding FROM vector_model", [], |r| Ok(ModelSignature { model_id: r.get(0)?, revision: r.get(1)?, dimensions: r.get(2)?, text_encoding: r.get(3)? }))?)).unwrap();
 let t = Instant::now(); let p = Projection::open(store.clone(), sig).unwrap(); println!("open {:?}", t.elapsed());
 if a[2] == "build" { let t = Instant::now(); p.rebuild(Tier::Cold, &AtomicBool::new(false)).unwrap(); println!("built {:?}", t.elapsed()); return }
 if a[2] == "merge" { let t = Instant::now(); let r = p.synchronize(Tier::Cold); println!("merged {:?} {:?}", t.elapsed(), r.is_ok()); return }
 let n: i64 = a[3].parse().unwrap(); let v: Vec<f32> = store.read(|t| Ok(t.sql().query_row("SELECT b.embedding FROM vector_blobs b WHERE b.seq=?", [n], |r| r.get::<_, Vec<u8>>(0))?)).unwrap().chunks(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
 let v: [f32; 768] = v.try_into().unwrap();
 for glance in [true, false] { let (m, b) = io(); let t = Instant::now(); let until = t + Duration::from_secs(60);
  let s = if glance { p.glance_archive(&v, 24, Pool::RawFallback, until) } else { p.search_archive(&v, 24, Pool::RawFallback, until) }; let (h, r) = s.finish(); let d = t.elapsed(); let (m2, b2) = io();
  println!("{} {:.3}s faults {} read {} MB ok {} hits {:?}", if glance { "glance" } else { "full" }, d.as_secs_f64(), m2 - m, (b2 - b) >> 20, r.is_ok(), h.iter().take(10).map(|h| h.target.clone()).collect::<Vec<_>>()); } }
