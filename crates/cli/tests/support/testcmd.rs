//! Test-only executable mirroring the four testcmd operations used by CUE's
//! script_test.go. Compiled in a temporary directory, never shipped as a CLI.
use std::env;
use std::path::Path;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn main() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    match args[0].as_str() {
        "concurrent" => {
            let (create, wait) = (&args[1], &args[2]);
            std::fs::write(create, b"dummy").unwrap();
            for _ in 0..50 {
                if Path::new(wait).exists() {
                    println!("wrote {create} and found {wait}");
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            panic!("timed out waiting for {wait}");
        }
        "exitcode" => std::process::exit(args[1].parse().unwrap()),
        "sleep_and_print" => {
            let ms = args[1].strip_suffix("ms").unwrap().parse().unwrap();
            thread::sleep(Duration::from_millis(ms));
            for message in &args[2..] {
                if message == "UNIX_MILLI" {
                    println!(
                        "{}",
                        SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap()
                            .as_millis()
                    );
                } else {
                    println!("{message}");
                }
            }
        }
        "expand" => {
            for arg in &args[1..] {
                let mut s = arg.clone();
                for (name, val) in env::vars() {
                    s = s.replace(&format!("${name}"), &val);
                }
                println!("{s}");
            }
        }
        cmd => panic!("unknown command {cmd}"),
    }
}
