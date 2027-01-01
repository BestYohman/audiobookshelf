fn main() {
    for file in ["app.rc", "app.ico", "app.manifest", "resource.h"] {
        println!("cargo:rerun-if-changed={file}");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let of = |name: &str| std::env::var(name).unwrap_or_default();
    let version = of("CARGO_PKG_VERSION");
    let parts = [of("CARGO_PKG_VERSION_MAJOR"), of("CARGO_PKG_VERSION_MINOR"), of("CARGO_PKG_VERSION_PATCH"), "0".into()].join(",");
    let folder = of("CARGO_MANIFEST_DIR").replace('\\', "/");
    let text = std::fs::read_to_string("app.rc").expect("app.rc").replace("@FOLDER@", &folder).replace("@PARTS@", &parts).replace("@VERSION@", &version);
    let file = std::path::Path::new(&of("OUT_DIR")).join("app.rc");
    std::fs::write(&file, text).expect("the folder for the results");
    embed_resource::compile(&file, embed_resource::NONE).manifest_required().expect("the resources can not be compiled");
}
