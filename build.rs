fn main() {
    // Compile the Material You 3 chrome. `app.slint` imports `theme.slint`, so both are tracked.
    let config = slint_build::CompilerConfiguration::new().with_style("material".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("failed to compile Slint UI");
    println!("cargo:rerun-if-changed=ui/theme.slint");
}
