fn main() {
  // Layer Shell must precede libwayland-client in the dynamic link order.
  for name in ["gtk4-layer-shell-0", "gtksourceview-5", "md4c"] {
    pkg_config::Config::new()
      .probe(name)
      .unwrap_or_else(|error| panic!("Required system library {name} unavailable: {error}"));
  }
}
