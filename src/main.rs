#![forbid(unsafe_code)]

fn main() {
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    // Regex matching and tree walks recurse; give them room on every platform.
    let t = std::thread::Builder::new().stack_size(512 << 20).spawn(move || cairn::cmd::main(args));
    let code = match t.map(|h| h.join()) {
        Ok(Ok(c)) => c,
        Ok(Err(_)) => 101,
        Err(e) => {
            eprintln!("fatal: cannot start: {}", e);
            128
        }
    };
    std::process::exit(code);
}
