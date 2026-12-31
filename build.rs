use std::{
   env,
   ffi::OsStr,
   fs,
   path::{
      Path,
      PathBuf,
   },
};

fn main() {
   println!("cargo::rustc-check-cfg=cfg(local_ext)");
   println!("cargo:rerun-if-changed=.local_ext");
   let Ok(raw) = fs::read_to_string(".local_ext") else {
      return;
   };
   let rel = raw.trim();
   if rel.is_empty() || !Path::new(rel).exists() {
      return;
   }
   println!("cargo:rerun-if-changed={rel}");
   let Ok(abs) = fs::canonicalize(rel) else {
      return;
   };
   let mod_name = Path::new(rel)
      .parent()
      .and_then(Path::file_name)
      .and_then(OsStr::to_str)
      .filter(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
      .unwrap_or("local_ext_impl");
   let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
   let stub = format!(
      "#[path = {abs:?}]\nmod {mod_name};\npub(crate) use {mod_name} as local_ext;\n"
   );
   fs::write(out.join("local_ext.rs"), stub).expect("write local_ext.rs");
   println!("cargo:rustc-cfg=local_ext");
}
