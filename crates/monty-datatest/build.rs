fn main() {
    pyo3_build_config::add_libpython_rpath_link_args();
    if let Some(executable) = pyo3_build_config::get().executable() {
        println!("cargo:rustc-env=MONTY_TEST_PYTHON={executable}");
    }
}
