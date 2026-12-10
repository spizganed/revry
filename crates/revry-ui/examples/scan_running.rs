//! Print the running apps that the picker would list.
fn main() {
    let audio = revry_ui::pwapps::detect(true).unwrap_or_default();
    for a in revry_ui::running::scan(&revry_ui::running::ScanRoots::system(), &audio) {
        println!(
            "{:<24} {:<32} game={} sound={} icon={}",
            a.name,
            a.title,
            a.game,
            a.sound,
            a.icon.is_some()
        );
    }
}
