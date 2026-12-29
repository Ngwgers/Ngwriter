use std::os::unix::process::CommandExt;
use std::process::Command;

fn main() {
  // A shared Cargo target directory can reuse this binary across checkouts.
  let cwd = std::env::current_dir().expect("Cannot read the working directory");
  let Some(root) = cwd
    .ancestors()
    .find(|p| p.join("packaging/build.sh").is_file())
  else {
    eprintln!("Run the packaging command in the Ngwriter repository.");
    std::process::exit(1);
  };
  let error = Command::new("bash")
    .current_dir(root)
    .arg("packaging/build.sh")
    .args(std::env::args_os().skip(1))
    .exec();
  eprintln!("Unable to run the packaging script: {error}");
  std::process::exit(1);
}
