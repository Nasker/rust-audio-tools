fn main() {
    // Propagate the esp-idf component cfgs (esp_idf_comp_*) to THIS crate —
    // build-script cfgs only apply to the package that emits them, so each
    // ESP consumer crate that uses component cfgs needs its own sysenv hook.
    println!("cargo::rustc-check-cfg=cfg(esp_idf_comp_espressif__mdns_enabled)");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("espidf") {
        embuild::espidf::sysenv::output();
    }
}
