fn main() {
    if let Err(error) = dim_endpoint::run_cli(std::env::args().skip(1)) {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}
