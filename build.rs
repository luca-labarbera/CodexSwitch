use std::{fs, path::Path};
fn files(dir: &Path, out: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let p = entry.unwrap().path();
        if p.is_dir() {
            files(&p, out)
        } else if p.extension().is_some_and(|s| s == "json") {
            out.push(fs::read_to_string(p).unwrap())
        }
    }
}
fn main() {
    println!("cargo:rerun-if-changed=config");
    let mut definitions = vec![];
    files(Path::new("config"), &mut definitions);
    definitions.sort();
    fs::write(
        Path::new(&std::env::var("OUT_DIR").unwrap()).join("registry.json"),
        format!("[{}]", definitions.join(",")),
    )
    .unwrap();
}
