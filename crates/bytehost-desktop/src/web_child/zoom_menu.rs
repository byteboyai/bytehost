//! 缩放快捷键(Ctrl+加 / 减 / 1)的菜单**数据**。安装(objc2)在 `apple.rs`。
//!
//! 为什么走菜单:浏览器页签装的是任意外部网页,按安全设计不注入脚本、不开 IPC(见 `pool.rs`),webview 拿着键盘
//! 焦点时宿主收不到按键。wry 子 webview 的 `performKeyEquivalent:` 恒返回 `NO`,于是按键会落到主菜单。菜单项只在
//! first responder 是池里的 webview 时启用,宿主自己的视图有焦点时按键照常走它自己的缩放处理,不会缩两次。

/// 用户要的缩放动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoomShortcut {
    In,
    Out,
    Reset,
}

/// 一个菜单项:快捷键修饰恒含 Control;`shift` 再加 Shift;`hidden` 的只提供快捷键、不在菜单里显示。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZoomItem {
    pub title: &'static str,
    pub key: &'static str,
    pub shift: bool,
    pub hidden: bool,
    pub action: ZoomShortcut,
}

pub fn zoom_menu_items() -> [ZoomItem; 4] {
    let item = |title, key, action| ZoomItem {
        title,
        key,
        shift: false,
        hidden: false,
        action,
    };
    [
        item("Zoom In", "=", ZoomShortcut::In),
        // 多数键盘上 `+` 要按 Shift:单独挂一项,只提供快捷键。
        ZoomItem {
            shift: true,
            hidden: true,
            ..item("Zoom In", "+", ZoomShortcut::In)
        },
        item("Zoom Out", "-", ZoomShortcut::Out),
        item("Actual Size", "1", ZoomShortcut::Reset),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_zoom_keys_match_what_the_app_pages_accept() {
        let got: Vec<_> = zoom_menu_items()
            .iter()
            .map(|i| (i.key, i.shift, i.hidden, i.action))
            .collect();
        assert_eq!(
            got,
            vec![
                ("=", false, false, ZoomShortcut::In),
                ("+", true, true, ZoomShortcut::In),
                ("-", false, false, ZoomShortcut::Out),
                ("1", false, false, ZoomShortcut::Reset),
            ]
        );
    }
}
