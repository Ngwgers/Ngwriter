use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

fn main() {
  let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
  let error = Command::new("bash")
    .current_dir(root)
    .arg("packaging/build.sh")
    .args(std::env::args_os().skip(1))
    .exec();
  eprintln!("Unable to run the packaging script: {error}");
  std::process::exit(1);
}
