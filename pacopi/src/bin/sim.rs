//! Host simulator entry point.
//!
//! ```sh
//! cargo sim                      # http://127.0.0.1:8080, on every interface
//! cargo sim -- 127.0.0.1:8080    # loopback only
//! cargo sim -- --render demo.wav 4
//! cargo sim -- --bank my.bank     # use a specific patch bank
//! ```
//!
//! `--render` is the offline acceptance path: it runs the same state/engine
//! pipeline for N seconds of the factory demo and writes a 48 kHz mono WAV.
//! No browser needed, so the audio can be inspected or listened to directly.

#[cfg(not(target_os = "none"))]
fn main() {
    let args: std::vec::Vec<String> = std::env::args().skip(1).collect();
    let mut addr = pacopi::sim::DEFAULT_ADDR.to_string();
    let mut bank = None;
    let mut render = None;
    let mut render_seconds = 3.0f32;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--render" => {
                i += 1;
                if i < args.len() {
                    render = Some(std::path::PathBuf::from(&args[i]));
                }
                i += 1;
                if let Some(seconds) = args.get(i).and_then(|arg| arg.parse::<f32>().ok()) {
                    render_seconds = seconds;
                    i += 1;
                }
            }
            "--bank" => {
                i += 1;
                if i < args.len() {
                    bank = Some(std::path::PathBuf::from(&args[i]));
                }
                i += 1;
            }
            "--addr" => {
                i += 1;
                if i < args.len() {
                    addr = args[i].clone();
                }
                i += 1;
            }
            "--help" | "-h" => {
                println!("pacopi sim [--addr HOST:PORT] [--bank FILE] [--render FILE [SECONDS]]");
                return;
            }
            other if !other.starts_with('-') => {
                addr = other.to_string();
                i += 1;
            }
            other => {
                eprintln!("sim: unknown option {other}");
                std::process::exit(2);
            }
        }
    }

    if let Some(path) = render {
        let seconds = render_seconds.clamp(0.05, 600.0);
        println!(
            "sim: rendering {seconds:.2} s of the factory demo to {}",
            path.display()
        );
        let samples = pacopi::sim::render_demo(seconds);
        if let Err(err) = pacopi::output::sim_output::write_wav(&path, 48_000, &samples) {
            eprintln!("sim: {err}");
            std::process::exit(1);
        }
        let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        let rms = if samples.is_empty() {
            0.0
        } else {
            (samples
                .iter()
                .map(|s| (*s as f64) * (*s as f64))
                .sum::<f64>()
                / samples.len() as f64)
                .sqrt()
        };
        println!(
            "sim: wrote {} samples ({:.2} s, peak {}, rms {:.0})",
            samples.len(),
            samples.len() as f32 / 48_000.0,
            peak,
            rms
        );
        return;
    }

    if let Err(err) = pacopi::sim::run_with_bank(&addr, bank) {
        eprintln!("sim: {err}");
        std::process::exit(1);
    }
}

#[cfg(target_os = "none")]
fn main() {}
