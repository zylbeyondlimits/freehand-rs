#[tokio::main]
async fn main() {
    let code = match freehand::cli::run().await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{e}");
            2
        }
    };
    std::process::exit(code);
}
