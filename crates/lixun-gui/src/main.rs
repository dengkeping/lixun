// Layer shell intercepts Wayland calls made by GTK. Link its shim directly
// on the executable so it loads before transitive libwayland-client.
#[link(name = "gtk4-layer-shell")]
unsafe extern "C" {}

fn main() -> anyhow::Result<()> {
    lixun_gui::run()
}
