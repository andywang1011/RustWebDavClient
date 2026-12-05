#[cfg(feature = "winfsp")]
fn main() {
    // winfsp-rs requires delay-loaded linking to winfsp-<arch>.dll.
    winfsp::build::winfsp_link_delayload();
}

#[cfg(not(feature = "winfsp"))]
fn main() {}
