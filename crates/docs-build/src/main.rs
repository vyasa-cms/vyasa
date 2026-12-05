//! The `vyasa-docs-build` command line: see the library docs for the arguments.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match vyasa_docs_build::options(&args).and_then(|o| vyasa_docs_build::build(&o)) {
        Ok(n) => eprintln!("{n} pages"),
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}
