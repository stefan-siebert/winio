use cfg_aliases::cfg_aliases;

fn main() {
    cfg_aliases! {
        win32: { all(windows, feature = "win32") },
        winui: { all(windows, feature = "winui") },
        gtk: { all(not(any(windows, target_vendor = "apple", target_os = "android")), feature = "gtk", not(feature = "qt")) },
    }
}
