fn main() {
    #[cfg(unix)]
    let code = proxyone_nmh::run();
    #[cfg(not(unix))]
    let code = {
        eprintln!("proxyone-nmh 仅支持 Linux");
        2
    };
    std::process::exit(code);
}
