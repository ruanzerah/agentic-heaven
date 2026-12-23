use std::path::PathBuf;

#[path = "ah/cli.rs"]
mod cli;
#[path = "ah/config.rs"]
mod config;
#[path = "ah/toml.rs"]
mod toml;

fn resolve_root() -> PathBuf {
    if let Ok(value) = std::env::var("AH_ROOT") {
        if !value.is_empty() {
            return PathBuf::from(config::resolve_path(&value));
        }
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    for dir in cwd.ancestors() {
        let deploy = dir.join("deploy");
        if deploy.join("docker-compose.yml").is_file() || deploy.join("ah").is_file() {
            return dir.to_path_buf();
        }
    }
    cwd
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = resolve_root();
    let root_str = config::path_to_string(&root);
    let code = cli::main(args, &root_str);
    if code != 0 {
        std::process::exit(code);
    }
}
