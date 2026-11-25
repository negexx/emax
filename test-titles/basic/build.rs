//! Links the test title as a no-CRT executable with a custom entry point.

fn main() {
    for arg in [
        "/NODEFAULTLIB",
        "/ENTRY:start",
        "/SUBSYSTEM:WINDOWS",
        "/DYNAMICBASE",
        "/FIXED:NO",
        "/Brepro",
    ] {
        println!("cargo:rustc-link-arg-bins={arg}");
    }
}
