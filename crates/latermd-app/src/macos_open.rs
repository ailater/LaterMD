//! macOS「双击 .md / 访达打开方式」的 odoc Apple Event 承接。
//!
//! 为什么必须有这个模块(而不是靠现有的单实例 IPC,见 [`crate::instance`]):
//! Finder 双击文件**不走 argv** —— macOS 把它投递成 `odoc` Apple Event
//! (2026-12-28 真机实测:冷启动 argv 只有可执行文件路径)。单实例 IPC 只
//! 覆盖 argv 带路径的场景(CLI、Linux/Windows 双击);macOS 双击没有 argv
//! 路径,Apple Event 一侧只能应用自己接。不接的后果:NSApplication 走
//! 默认处理,弹「The document … could not be opened. LaterMD cannot open
//! files in the "Markdown 文档" format」系统告警 —— 文件关联
//! (packaging/macos/Info.plist,2026-10-16)声明得再全也拦不住这一步,
//! mac 真机实测即此症状。
//!
//! ## 方案选型(两条实测死路,别再走)
//!
//! 1. **替换 `NSApp.delegate` 为自己的 NSApplicationDelegate** —— winit
//!    的 `platform/macos.rs` 文档声称「winit 保证不注册 application
//!    delegate,用户可以注册自己的」,这对 0.30.13 **已失真**:实际代码
//!    method-swizzle 了 `NSApplication.sendEvent:`,每次事件都调
//!    `ApplicationDelegate::get`,断言 `NSApp.delegate` 仍是 winit 注册的
//!    那个(`app_state.rs` 的「tried to get a delegate that was not the one
//!    Winit has registered」)。实测 setDelegate 后**启动即 SIGABRT**
//!    (2026-12-28,第一个事件就进断言)。
//! 2. **NSAppleEventManager 注册 `('aevt','odoc')` 回调** —— 能编译能跑,
//!    但真机实测**只有运行中实例收得到事件,冷启动(双击时 app 未运行,
//!    LS 拉起后投递的第一发)永远收不到**:AppKit 在 `sharedApplication`
//!    时也往 NSAppleEventManager 压入自己的内部 odoc handler(后压先
//!    出),它发现 delegate 不响应 `application:openFiles:` 便自行吞掉,
//!    轮不到我们先注册的回调。
//!
//! ## 现方案:给 winit 的 delegate 类补方法
//!
//! AppKit 内部 handler 对 odoc 的正确处理路径是「转交 delegate 的
//! `application:openFiles:` / `application:openURLs:`」。winit 的 delegate
//! 类**没有实现**这些 optional 方法(全 crate grep 零命中)——那就在
//! 运行期用 `class_addMethod` 给这个类补上实现:`respondsToSelector:` 变
//! YES 后,AppKit 自己会把文件送进我们的 IMP。不换 delegate 实例,winit
//! 的所有权断言无感;注册时机(AppKit handler 之后)也无所谓,因为补的
//! 是 AppKit handler 要调用的那个方法本身,而不是和它竞争的另一个
//! handler。这是把「应用收文件」挂回 AppKit 期望的挂点。
//!
//! macOS 27 真机实测:运行中实例收到 odoc 走的是 **`openURLs:`**(现代
//! 路径),补上后路径正确进队、文件开进已有窗口、不再弹系统告警。
//!
//! ## 已知边界:冷启动(LS 拉起 + 首发事件)仍收不到 odoc
//!
//! 同机对照实验(2026-12-28):TextEdit 冷启动能开;`open -a` 报成功;
//! 本补丁双 selector 均在位(`class_addMethod` 返回 true);把补丁提前到
//! main、改 AE-manager 注册、换非 TCC 目录、查 argv/env,冷启动事件都
//! **不进进程** —— 连 20 行的裸 winit 0.30 最小应用也复现,与 eframe
//! 无关,判定为 winit 0.30 在该系统上的上游缺口(启动握手期的 odoc 被
//! AppKit/winit 的某个更早环节吞掉)。后果:app 未运行时双击 md 会正常
//! 拉起 LaterMD 但停在欢迎页(不再弹告警)。 workaround:先开 LaterMD
//! 再开文件(运行中实例实测可靠)。待上游 winit 修复或升级后复核。
//!
//! 队列与 ctx 是进程级单例(NSApplication 每进程只有一个),因此用
//! static 而不是挂在 App 上;消费在 [`crate::ui::layout`] 的每帧归约,
//! 与其它入口(文件树点击、拖入、启动参数、IPC 转发)收敛到同一条
//! `FileSelected`:同路径激活已有标签。无头测试不安装、不碰全局
//! AppKit(`App::default` 路径零 ObjC 调用,与 mac_menu 同一条红线)。

use std::ffi::CStr;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use eframe::egui;
use objc2::ffi::class_addMethod;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{msg_send, sel};
use objc2_app_kit::NSApplication;
use objc2_foundation::{NSArray, NSString};

/// 待打开路径队列:IMP(AppKit 线程)写入,每帧归约消费。
///
/// `Mutex::poisoned` 时取内层继续(IMP 不会 panic,毒化不可达;真发生
/// 也只是丢一批待开文件,不该把归约炸掉)。
static PENDING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// 应用 ctx:IMP 用它把闲置窗口唤醒(双击时窗口多半无事件不重绘,
/// 不唤醒路径要躺到下一次任意事件才被消费)。
static APP_CTX: OnceLock<egui::Context> = OnceLock::new();

/// `v@:@@`:void( self, _cmd, NSApplication*, NSArray<NSString*>* )。
/// 与 `application:openFiles:` 的 ObjC 签名逐位对应,错一位就是 ABI 事故。
/// `application:openURLs:` 形状相同(第三参换成 `NSArray<NSURL>`),
/// 同一编码可复用。
const OPEN_FILES_ENCODING: &CStr = c"v@:@@";

/// `application:openFiles:` 的 IMP。AppKit 保证 `filenames` 非 null;
/// 本体只做「解析路径 + 入队 + 唤醒帧」,任何一步都不 panic
/// (extern 函数里 panic = 进程 abort)。
unsafe extern "C-unwind" fn open_files_imp(
    _this: *const AnyObject,
    _cmd: Sel,
    _application: *const NSApplication,
    filenames: *const NSArray<NSString>,
) {
    let paths = if filenames.is_null() {
        Vec::new()
    } else {
        paths_from(&*filenames)
    };
    if !paths.is_empty() {
        // extend 而非覆盖:一帧之内理论上可能来两个 odoc(罕见),
        // 丢文件比晚一帧消费更糟。
        if let Ok(mut pending) = PENDING.lock() {
            pending.extend(paths);
        }
    }
    // 冷启动期 ctx 尚未挂上,但首帧归约反正会清空队列,不依赖这步。
    if let Some(ctx) = APP_CTX.get() {
        ctx.request_repaint();
    }
}

/// ObjC 数组 → 路径列。抽成自由函数是给单测一个不碰运行期补丁的入口:
/// NSString→String→PathBuf 是纯 UTF-8 串接,中文名原样存活(中文路径是
/// 主场景,不是边角)。
fn paths_from(filenames: &NSArray<NSString>) -> Vec<PathBuf> {
    filenames
        .into_iter()
        .map(|name| PathBuf::from(name.to_string()))
        .collect()
}

/// URL 数组 → 路径列(`application:openURLs:` 的载荷形状)。
fn paths_from_urls(urls: &NSArray<objc2_foundation::NSURL>) -> Vec<PathBuf> {
    urls.into_iter()
        .filter_map(|url| {
            let path = url.path()?;
            Some(PathBuf::from(path.to_string()))
        })
        .collect()
}

/// 给 winit 的 NSApplication delegate 类补上 `application:openFiles:` 与
/// `application:openURLs:`,并把应用 ctx 记给 IMP。在 cc 闭包里调用 ——
/// 那时 winit 已建好自己的 delegate(`EventLoop::new` 先于 AppCreator),
/// AppKit 的 odoc 分发又只在 runloop 开泵之后,两头都赶得上。
///
/// 两个 selector 都补:`openURLs:` 是 10.13+ 的现代路径(macOS 27 真机
/// 实测文档打开走的是它,`openFiles:` 根本不触发),`openFiles:` 是老
/// 系统的路径,留着兼容(两个载荷形状相同,各配一个 IMP)。
///
/// 只补类,不换实例:`NSApp.delegate` 仍是 winit 的那个,其
/// `sendEvent:` swizzle 的所有权断言不受影响。
pub fn install(ctx: &egui::Context) {
    let Some(mtm) = objc2_foundation::MainThreadMarker::new() else {
        return; // 无头测试:不在主线程,不碰 AppKit
    };
    let _ = APP_CTX.set(ctx.clone());
    let app = NSApplication::sharedApplication(mtm);
    let Some(delegate) = app.delegate() else {
        // winit 保证自己注册 delegate(其 sendEvent swizzle 依赖它),
        // None 只能说明 winit 版本行为变了 —— 明确报错而不是静默失效。
        eprintln!("LaterMD: NSApplication 没有 delegate,双击 .md 打开将不可用");
        return;
    };
    // SAFETY: `class` 无参数无返回风险,对任意合法 ObjC 对象可发。
    let cls: *const AnyClass = unsafe { msg_send![&*delegate, class] };
    assert!(!cls.is_null(), "delegate 的 class 为空");
    // SAFETY: 类是运行期构造的合法 ObjC 类;imp 与 types("v@:@@")逐位
    // 对应两个 selector 的签名;补上后 AppKit 经
    // respondsToSelector → objc_msgSend 调用,参数由运行时按编码装配。
    // winit 未实现这两个方法(模块文档),addMethod 必然成功;返回
    // false 说明未来 winit 自己实现了 —— 让位并提示,不强抢。
    // (两条各写各的:函数指针类型不同,没法进同一个数组。)
    let added_files = unsafe {
        class_addMethod(
            cls.cast_mut(),
            sel!(application:openFiles:),
            std::mem::transmute::<
                unsafe extern "C-unwind" fn(
                    *const AnyObject,
                    Sel,
                    *const NSApplication,
                    *const NSArray<NSString>,
                ),
                Imp,
            >(open_files_imp),
            OPEN_FILES_ENCODING.as_ptr(),
        )
    };
    let added_urls = unsafe {
        class_addMethod(
            cls.cast_mut(),
            sel!(application:openURLs:),
            std::mem::transmute::<
                unsafe extern "C-unwind" fn(
                    *const AnyObject,
                    Sel,
                    *const NSApplication,
                    *const NSArray<objc2_foundation::NSURL>,
                ),
                Imp,
            >(open_urls_imp),
            OPEN_FILES_ENCODING.as_ptr(),
        )
    };
    if !bool::from(added_files) || !bool::from(added_urls) {
        eprintln!("LaterMD: winit delegate 已自带 open 系列实现,跳过补丁(请核对该版本的双击行为)");
    }
}

/// `application:openURLs:` 的 IMP(macOS 10.13+ 的现代路径,文档打开在
/// 新系统上优先走它;载荷是 file URL 数组)。
unsafe extern "C-unwind" fn open_urls_imp(
    _this: *const AnyObject,
    _cmd: Sel,
    _application: *const NSApplication,
    urls: *const NSArray<objc2_foundation::NSURL>,
) {
    let paths = if urls.is_null() {
        Vec::new()
    } else {
        paths_from_urls(&*urls)
    };
    if !paths.is_empty() {
        // extend 而非覆盖:一帧之内理论上可能来两个 odoc(罕见),
        // 丢文件比晚一帧消费更糟。
        if let Ok(mut pending) = PENDING.lock() {
            pending.extend(paths);
        }
    }
    if let Some(ctx) = APP_CTX.get() {
        ctx.request_repaint();
    }
}

/// 取走自上帧以来到达的路径。与 `instance::Primary::take_incoming`
/// 同名同语义,消费点也在同一处(layout::reduce)。
pub fn take_incoming() -> Vec<PathBuf> {
    std::mem::take(
        &mut PENDING
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_foundation::NSURL;

    /// `paths_from` 走真 `NSArray<NSString>`:迭代、顺序、多扩展名与中文
    /// 路径。NSString/NSArray 是线程安全类,构造与遍历不需要主线程,
    /// headless(并行)测试可用 —— 与「不碰全局 AppKit」红线不冲突。
    #[test]
    fn converts_filenames_preserving_order_and_non_ascii() {
        // from_slice 收 &[&NSString],临时 Retained 先落绑定再取引用。
        let a = NSString::from_str("/tmp/一.md");
        let b = NSString::from_str("/tmp/b.markdown");
        let c = NSString::from_str("/Users/坤/文档/笔记.md");
        let names: objc2::rc::Retained<NSArray<NSString>> = NSArray::from_slice(&[&a, &b, &c]);
        assert_eq!(
            paths_from(&names),
            vec![
                PathBuf::from("/tmp/一.md"),
                PathBuf::from("/tmp/b.markdown"),
                PathBuf::from("/Users/坤/文档/笔记.md"),
            ]
        );
    }

    /// PENDING 的取件语义:一次全取、按到达序、取后即空。进程级单例,
    /// 测试直接操纵静态队列(不装 delegate,不碰 AppKit)。
    #[test]
    fn take_incoming_drains_pending_in_order() {
        PENDING.lock().unwrap().clear();
        PENDING.lock().unwrap().extend([
            PathBuf::from("/tmp/一.md"),
            PathBuf::from("/tmp/b.markdown"),
        ]);
        assert_eq!(
            take_incoming(),
            vec![
                PathBuf::from("/tmp/一.md"),
                PathBuf::from("/tmp/b.markdown")
            ]
        );
        assert!(take_incoming().is_empty(), "取后应清空");
    }

    /// `NSURL::fileURLWithPath_isDirectory` 构造的 URL 转 path 应保留
    /// 中文名 —— 锁住「fileURL 翻译」这一层(openURLs/openFiles 的真实
    /// 载荷是 file URL 形状,AppKit 把它给到 delegate 前已是 URL)。
    #[test]
    fn file_url_path_preserves_non_ascii() {
        let ns = NSString::from_str("/Users/坤/桌面验证.md");
        let url = NSURL::fileURLWithPath_isDirectory(&ns, false);
        let path = url.path().expect("fileURL 必有 path");
        assert_eq!(path.to_string(), "/Users/坤/桌面验证.md");
    }
}
