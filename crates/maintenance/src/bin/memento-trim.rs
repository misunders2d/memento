use std::path::Path;

fn main() {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    if !(1..=2).contains(&args.len()) {
        eprintln!("Usage: memento-trim OFFLINE_DATA_DIRECTORY [NEW_DATA_DIRECTORY]");
        std::process::exit(2)
    }
    match memento_maintenance::trim::run(Path::new(&args[0]), args.get(1).map(Path::new)) {
        Ok(report) => println!("{report}"),
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2)
        }
    }
}
