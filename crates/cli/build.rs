#[path = "../server/version_build.rs"]
mod version_build;

fn main() {
    version_build::run();
}
