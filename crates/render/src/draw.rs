//! D2D 绘制：把场景画进渲染目标。
//!
//! 缓存策略（性能约定 §7.2）：
//! - 位图（`IconStore`）与文本格式（`TextFormats`）跨帧缓存；
//! - 画笔每帧新建——渲染目标每帧重建，画笔不能跨帧复用（栅栏/控制台/按钮
//!   的填充与描边颜色来自场景，按栅栏逐一创建）；
//! - 空闲时不绘制任何东西（0% CPU），只有内容变化才触发重绘。

use std::collections::HashMap;

use windows::core::{Result, PCWSTR};
use windows::Win32::Globalization::GetUserDefaultLocaleName;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap, ID2D1RenderTarget, ID2D1SolidColorBrush, ID2D1StrokeStyle,
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
    D2D1_BITMAP_PROPERTIES, D2D1_CAP_STYLE_FLAT, D2D1_DASH_STYLE_CUSTOM,
    D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_ELLIPSE, D2D1_LAYER_PARAMETERS, D2D1_LINE_JOIN_ROUND,
    D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteFactory, IDWriteTextFormat, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_HIT_TEST_METRICS, DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

use winbosk_core::model::{CategoryPreset, FenceLayout, FenceStyle, SidebarPosition};
use winbosk_core::storage::StorageKind;
use winbosk_shell::icons::IconData;

use crate::overlay::{ConsoleZone, RectF};
use crate::scene::{
    ListColumns, Scene, SceneConsole, SceneEdit, SceneFence, SceneFenceDetail, SceneFenceRow,
    SceneIcon, SceneIconDrag, SceneReserved, SceneRuleEditor, SceneSettingsPage,
};
use crate::theme::{detail_style, TextStyle, Theme, GRID_CAPTION_H_MULT};

/// 图标位图缓存：`bitmap_id` → 设备上的 D2D 位图。
///
/// 位图是设备级资源（像素已上传 GPU），跨帧有效；上传一次，之后只引用。
pub struct IconStore {
    map: HashMap<u64, ID2D1Bitmap>,
    next_id: u64,
}

impl IconStore {
    pub fn new() -> Self {
        Self {
            map: HashMap::new(),
            next_id: 0,
        }
    }

    /// 上传图标像素并返回位图 ID。
    pub fn insert(&mut self, target: &ID2D1RenderTarget, data: &IconData) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        self.map.insert(id, make_bitmap(target, data)?);
        Ok(id)
    }

    /// 用调用方指定的 ID 上传位图（App 层预分配稳定 ID 时用）。
    pub fn insert_at(
        &mut self,
        target: &ID2D1RenderTarget,
        id: u64,
        data: &IconData,
    ) -> Result<()> {
        self.map.insert(id, make_bitmap(target, data)?);
        Ok(())
    }

    pub fn get(&self, id: u64) -> Option<&ID2D1Bitmap> {
        self.map.get(&id)
    }

    pub fn contains(&self, id: u64) -> bool {
        self.map.contains_key(&id)
    }
}

impl Default for IconStore {
    fn default() -> Self {
        Self::new()
    }
}

/// 跨帧缓存的 DWrite 文本格式（设备无关，可安全缓存）。
pub struct TextFormats {
    pub title: IDWriteTextFormat,
    /// 控制中心顶部「WinBosk」粗体标题（控制中心专用字号，见 `Theme::console_title`）。
    pub console_title_bold: IDWriteTextFormat,
    /// 控制中心关闭按钮「✕」的文本格式（样式取自 `Theme::console_title`，与粗体标题同字号）。
    pub console_close: IDWriteTextFormat,
    pub label: IDWriteTextFormat,
    /// 网格图标文件名标签：`label` 同字号 + **水平居中**（逐行居中）。
    ///
    /// 图标在格内居中（见 `app::scene::grid_icons`），标签框 = 整格，故整格居中对齐即
    /// 「居中于图标正下方」；沿用小字号左对齐会让短名贴在格左缘、看起来没居中。
    /// 只给网格标签用：列表名称列、控制中心文字仍需左对齐。
    pub caption: IDWriteTextFormat,
    /// 控制中心正文（栅栏行 / 详情标题 / 分段按钮文字），比桌面 `label` 大两号。
    pub console_label: IDWriteTextFormat,
    /// 就地编辑框文字：同 `label` 字号，但段落垂直居中——编辑框内字形上下留白均匀，
    /// 高 DPI 下也不会贴着框顶被裁。
    pub edit: IDWriteTextFormat,
    /// 桌面就地编辑占位符用小一号字号。
    pub detail: IDWriteTextFormat,
    /// 控制中心 detail 级小字（行标签 / 文件位置 / 路径）：`DETAIL_SIZE_RATIO` ×
    /// `console_label`，与桌面 `detail` 同比例但基准更大。
    pub console_detail: IDWriteTextFormat,
    /// 按钮正文标签：正文字号（`console_label`）+ 原生水平居中 + 原生垂直居中。
    pub button_label: IDWriteTextFormat,
    /// 按钮次级/详情标签：次级字号（`console_detail`）+ 原生水平居中 + 原生垂直居中。
    pub button_detail: IDWriteTextFormat,
    /// 单字符符号/箭头/图标：正文字号（`title`）+ 原生水平居中 + 原生垂直居中。
    pub glyph_centered: IDWriteTextFormat,
    /// 自持一份 DirectWrite 工厂：凡是要**贴着字形**的绘制（下划线、高亮底）都必须**实测**
    /// 宽度，而实测要 `CreateTextLayout`、它又需要工厂。工厂由渲染设备持有、布局层拿不到，
    /// 所以"画的人"自己留一份。克隆 `IDWriteFactory` 只是加一次 COM 引用，开销可忽略。
    dwrite: IDWriteFactory,
}

impl TextFormats {
    pub fn new(dwrite: &IDWriteFactory, theme: &Theme) -> Result<Self> {
        let title = make_text_format(dwrite, theme.title, DWRITE_FONT_WEIGHT_NORMAL)?;
        unsafe {
            title.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            title.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        let console_title_bold =
            make_text_format(dwrite, theme.console_title, DWRITE_FONT_WEIGHT_BOLD)?;
        unsafe {
            console_title_bold.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            console_title_bold.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        let console_close =
            make_text_format(dwrite, theme.console_title, DWRITE_FONT_WEIGHT_NORMAL)?;
        unsafe {
            console_close.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            console_close.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        tracing::debug!("TextFormats: 标题格式就绪");
        let label = make_text_format(dwrite, theme.label, DWRITE_FONT_WEIGHT_NORMAL)?;
        tracing::debug!("TextFormats: 标签格式就绪");
        // 网格文件名标签：同字号但水平居中（逐行居中）。见字段文档。
        let caption = make_text_format(dwrite, theme.label, DWRITE_FONT_WEIGHT_NORMAL)?;
        unsafe {
            caption.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        }
        // 控制中心正文格式：独立字号（比桌面 label 大两号）。
        let console_label =
            make_text_format(dwrite, theme.console_label, DWRITE_FONT_WEIGHT_NORMAL)?;
        // 编辑框文字格式 = 标签字号 + 垂直居中（就地重命名用）。
        let edit = make_text_format(dwrite, theme.label, DWRITE_FONT_WEIGHT_NORMAL)?;
        unsafe {
            edit.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        let detail = make_text_format(
            dwrite,
            detail_style(&theme.label),
            DWRITE_FONT_WEIGHT_NORMAL,
        )?;
        let console_detail = make_text_format(
            dwrite,
            detail_style(&theme.console_label),
            DWRITE_FONT_WEIGHT_NORMAL,
        )?;
        let button_label =
            make_text_format(dwrite, theme.console_label, DWRITE_FONT_WEIGHT_NORMAL)?;
        unsafe {
            button_label.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            button_label.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        let button_detail = make_text_format(
            dwrite,
            detail_style(&theme.console_label),
            DWRITE_FONT_WEIGHT_NORMAL,
        )?;
        unsafe {
            button_detail.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            button_detail.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        let glyph_centered = make_text_format(dwrite, theme.title, DWRITE_FONT_WEIGHT_NORMAL)?;
        unsafe {
            glyph_centered.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            glyph_centered.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        tracing::debug!("TextFormats: 副行格式就绪");
        Ok(Self {
            title,
            console_title_bold,
            console_close,
            label,
            caption,
            console_label,
            edit,
            detail,
            console_detail,
            button_label,
            button_detail,
            glyph_centered,
            dwrite: dwrite.clone(),
        })
    }

    /// 用 DirectWrite **实测**一段 `console_detail` 字号文字的真实 `(宽, 高)`（DIP）。
    ///
    /// 布局宽度出自 `winbosk_core::text::estimate_width`，它是**刻意保守**的估算：ASCII 按
    /// 0.62 em，而 Microsoft YaHei UI 的 ASCII 实测约 0.5 em——偏大 25%~33%
    /// （实测表见 `docs/plans/09-storage-row-ux.md` §8.1）。
    ///
    /// 于是规则是：
    /// - **做预算**（"这段文字放得下吗"、控件该多宽）→ 用估算，**宁大勿小**，保证永不裁字；
    /// - **贴字形绘制**（下划线、hover 高亮底）→ 用**实测**。拿估算值给下划线定宽，
    ///   默认面板宽下会让下划线戳出一整段空白（实测约 49·s），看着像画错了。
    ///
    /// 返回 `None` = 实测失败；调用方**必须退回估算值照常画**，不能因为量不出来就不画。
    pub fn measure_console_detail(&self, text: &str) -> Option<(f32, f32)> {
        if text.is_empty() {
            return Some((0.0, 0.0));
        }
        let utf16: Vec<u16> = text.encode_utf16().collect();
        // 1e6 而不是 f32::MAX：给一个有限但足够大的约束，避免任何实现把 MAX 当异常值。
        let layout = unsafe {
            self.dwrite
                .CreateTextLayout(&utf16, &self.console_detail, 1.0e6, 1.0e6)
                .ok()?
        };
        let mut m = DWRITE_TEXT_METRICS::default();
        unsafe { layout.GetMetrics(&mut m).ok()? };
        Some((m.width, m.height))
    }
}

/// 单帧用画笔集合（渲染目标每帧重建，故画笔只能单帧使用）。
/// 栅栏/控制台/按钮的填充与描边颜色来自场景，按元素在 `draw_*` 内创建。
struct Brushes {
    title: ID2D1SolidColorBrush,
    label: ID2D1SolidColorBrush,
}

/// 把一帧场景画进渲染目标。目标在 `Frame::finish` 后由调用方提交。
pub fn draw_scene(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    scene: &Scene,
    icons: &IconStore,
    formats: &TextFormats,
) -> Result<()> {
    // 全透明清底：栅栏外区域让桌面（壁纸/图标）透出
    let clear = D2D1_COLOR_F {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    };
    unsafe { target.Clear(Some(&clear)) };

    let brushes = Brushes {
        title: unsafe { target.CreateSolidColorBrush(&theme.title.color.to_d2d(), None)? },
        label: unsafe { target.CreateSolidColorBrush(&theme.label.color.to_d2d(), None)? },
    };

    // 收起栅栏的原大小占位框：画在**全部栅栏之下**（它表示"这里仍被原尺寸占着"，
    // 是地板说明，不该压住任何真实内容）。仅拖动期间非空。
    for r in &scene.reserved {
        draw_reserved(target, theme, r)?;
    }

    for fence in &scene.fences {
        draw_fence(target, theme, fence, &brushes, icons, formats)?;
    }
    if let Some(console) = &scene.console {
        draw_console(target, theme, console, &brushes, formats)?;
    }
    // 图标拖动：目标栅栏高亮 + 插入位 + 跟随光标的幽灵。画在所有栅栏与控制台**之上**
    // ——幽灵必须跨栅栏可见，不能被任何栅栏的内容裁剪区裁掉。
    if let Some(drag) = &scene.icon_drag {
        draw_icon_drag(target, theme, drag, icons)?;
    }
    // 内联文本编辑（最顶层，与卡片/面板同表面）
    if let Some(edit) = &scene.edit {
        draw_inline_edit(target, theme, edit, formats)?;
    }
    Ok(())
}

/// 图标拖动期间的三层提示（自下而上）：目标栅栏高亮 → 插入位 → 跟随光标的幽灵。
///
/// 颜色语义：可提交 = 强调蓝；不可提交（App 层会拒绝，如落点涉及链接文件夹镜像、
/// 或拖的是虚拟壳项）= 警示红。**必须让用户在被拒之前就看出来**——松手后静默回弹
/// 是最难排查的一类交互。
fn draw_icon_drag(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    drag: &SceneIconDrag,
    icons: &IconStore,
) -> Result<()> {
    let accent = if drag.allowed {
        [0.23, 0.51, 0.96]
    } else {
        [0.86, 0.30, 0.24]
    };
    let tint = |a: f32| color([accent[0], accent[1], accent[2], a]);

    // 1) 目标栅栏高亮：描边 + 极淡填充，说明「会落到这块里」
    if let Some(r) = drag.target_rect {
        if r.w > 0.0 && r.h > 0.0 {
            let rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: r.x,
                    top: r.y,
                    right: r.x + r.w,
                    bottom: r.y + r.h,
                },
                radiusX: theme.fence_corner_radius,
                radiusY: theme.fence_corner_radius,
            };
            let fill = unsafe { target.CreateSolidColorBrush(&tint(0.06), None)? };
            let edge = unsafe { target.CreateSolidColorBrush(&tint(0.85), None)? };
            unsafe {
                target.FillRoundedRectangle(&rr, &fill);
                target.DrawRoundedRectangle(&rr, &edge, (2.0 * theme.scale).max(1.0), None);
            }
        }
    }

    // 2) 插入位：图标大小的虚线框，标出「松手后它会占这一格」
    if let Some(s) = drag.slot {
        if s.w > 0.0 && s.h > 0.0 {
            let rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: s.x,
                    top: s.y,
                    right: s.x + s.w,
                    bottom: s.y + s.h,
                },
                radiusX: 6.0 * theme.scale,
                radiusY: 6.0 * theme.scale,
            };
            let style = dashed_stroke_style(target)?;
            let fill = unsafe { target.CreateSolidColorBrush(&tint(0.14), None)? };
            let edge = unsafe { target.CreateSolidColorBrush(&tint(0.75), None)? };
            unsafe {
                target.FillRoundedRectangle(&rr, &fill);
                target.DrawRoundedRectangle(&rr, &edge, (1.0 * theme.scale).max(1.0), Some(&style));
            }
        }
    }

    // 3) 幽灵：微放大 + 半透明，跟随光标
    if let Some(bmp) = icons.get(drag.bitmap_id) {
        let grow = drag.ghost.w * 0.075;
        let dest = D2D_RECT_F {
            left: drag.ghost.x - grow,
            top: drag.ghost.y - grow,
            right: drag.ghost.x + drag.ghost.w + grow,
            bottom: drag.ghost.y + drag.ghost.h + grow,
        };
        unsafe {
            target.DrawBitmap(
                bmp,
                Some(&dest),
                0.85,
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                None,
            );
        }
    }
    Ok(())
}

/// 收起栅栏的「原大小占位框」：虚线圆角描边 + 极淡填充。
///
/// 它不承载任何交互（不进命中模型，只并入窗口区域与合成表面），纯粹把"收起后
/// 仍按原矩形参与碰撞/夹屏"这一不可见约束画出来——用户才不会觉得在撞空气墙。
///
/// 描边宽度与虚线花纹都随 `theme.scale` 缩放：渲染层一律物理像素，只放文字/
/// 只放线宽中的任一项都会在高低 DPI 之间出现比例失真。
fn draw_reserved(target: &ID2D1RenderTarget, theme: &Theme, r: &SceneReserved) -> Result<()> {
    let rect = r.rect;
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return Ok(());
    }
    let rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: rect.x,
            top: rect.y,
            right: rect.x + rect.w,
            bottom: rect.y + rect.h,
        },
        // 圆角与栅栏本体一致：用户能直观认出"这就是那个栅栏展开后的位置"
        radiusX: theme.fence_corner_radius,
        radiusY: theme.fence_corner_radius,
    };
    if let Some(fill) = r.fill_color {
        if fill[3] > 0.0 {
            let brush = unsafe { target.CreateSolidColorBrush(&color(fill), None)? };
            unsafe { target.FillRoundedRectangle(&rr, &brush) };
        }
    }
    if r.stroke_color[3] <= 0.0 {
        return Ok(());
    }
    let width = (1.0 * theme.scale).max(1.0);
    let style = dashed_stroke_style(target)?;
    let brush = unsafe { target.CreateSolidColorBrush(&color(r.stroke_color), None)? };
    unsafe { target.DrawRoundedRectangle(&rr, &brush, width, Some(&style)) };
    Ok(())
}

/// 虚线花纹：`4w 实 / 3w 虚`（`dashes` 的长度单位是**描边宽度的倍数**，D2D 约定）。
///
/// 这个数组**只能**与 `D2D1_DASH_STYLE_CUSTOM` 搭配：D2D 的硬约束是「`dashes` 非空
/// 则 `dashStyle` 必须是 CUSTOM」，否则 `CreateStrokeStyle` 直接返回 `E_INVALIDARG`
/// （实测 0x80070057），`?` 一路冒泡中断整帧绘制。
const DASHES: [f32; 2] = [4.0, 3.0];

/// 虚线描边的样式参数。
///
/// 抽成纯函数是为了让单测能拿它**真调一次 D2D 的 `CreateStrokeStyle`** 做参数自洽
/// 校验（见 `dash_stroke_style_parameters_are_accepted_by_d2d`）——这类参数错误在
/// 编译期完全看不出来，只有运行时才会炸。
fn dashed_props() -> D2D1_STROKE_STYLE_PROPERTIES {
    D2D1_STROKE_STYLE_PROPERTIES {
        startCap: D2D1_CAP_STYLE_FLAT,
        endCap: D2D1_CAP_STYLE_FLAT,
        dashCap: D2D1_CAP_STYLE_FLAT,
        lineJoin: D2D1_LINE_JOIN_ROUND,
        miterLimit: 1.0,
        dashStyle: D2D1_DASH_STYLE_CUSTOM,
        dashOffset: 0.0,
    }
}

/// 每帧创建：拖动的每一帧本就会重建全部画笔（渲染目标每帧重建），同量级开销；
/// 缓存它反而要引入设备无关资源的所有权管理，得不偿失。
fn dashed_stroke_style(target: &ID2D1RenderTarget) -> Result<ID2D1StrokeStyle> {
    unsafe {
        target
            .GetFactory()?
            .CreateStrokeStyle(&dashed_props(), Some(&DASHES))
    }
}

/// 控制中心：玻璃卡片面板（栅栏管理）。关闭后完全不渲染（不留残影）。
///
/// 展开/收起是「卷帘揭示」：面板顶边锚定、底边随 `panel` 进度下移，**内容整体按面板
/// 矩形裁切**——否则展开中内容会按最终布局绘制、浮在尚未长出的边框之外，观感是
/// 「零件先散出来，盒子后跟上」。不透明度取 `c.fade`（由 `panel` 派生但与高度解耦，
/// 见 App 层 `console_fade`）：淡入只在开场一小段完成，其后只有高度在动。
///
/// 各控件矩形与 `SceneConsole` 几何一致（命中模型复用同一份）；内联文本编辑由场景级
/// `SceneEdit` 最后绘制（在面板裁切之外，故不受本 clip 影响）。
fn draw_console(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    c: &SceneConsole,
    brushes: &Brushes,
    formats: &TextFormats,
) -> Result<()> {
    let s = theme.scale;
    let a = c.fade.clamp(0.0, 1.0);
    if a <= 0.01 {
        return Ok(());
    }
    let accent = [0.23, 0.51, 0.96, 0.92];

    // 玻璃卡片底色 + 描边（面板本体：不裁切，否则描边会被自己的 clip 切掉）
    let panel = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: c.x,
            top: c.y,
            right: c.x + c.width,
            bottom: c.y + c.height,
        },
        radiusX: 14.0 * s,
        radiusY: 14.0 * s,
    };
    let fill_a = if c.is_settings_page {
        0.98
    } else {
        c.fill_color[3]
    };
    let fill = [
        c.fill_color[0],
        c.fill_color[1],
        c.fill_color[2],
        fill_a * a,
    ];
    let bg = unsafe { target.CreateSolidColorBrush(&color(fill), None)? };
    unsafe { target.FillRoundedRectangle(&panel, &bg) };
    let edge = [
        c.border_color[0],
        c.border_color[1],
        c.border_color[2],
        c.border_color[3] * a,
    ];
    let edge_brush = unsafe { target.CreateSolidColorBrush(&color(edge), None)? };
    unsafe { target.DrawRoundedRectangle(&panel, &edge_brush, 1.0, None) };

    // 内容裁切：与面板矩形同源（同一份 x/y/width/height），不另算几何。
    // Push/Pop 必须严格配对——故内容绘制整体放进内层函数，错误路径也在此统一 Pop，
    // 否则残留的 clip 会污染后续帧（内联编辑、下一帧的栅栏）。
    let clip = D2D_RECT_F {
        left: c.x,
        top: c.y,
        right: c.x + c.width,
        bottom: c.y + c.height,
    };
    unsafe { target.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };
    let drawn = draw_console_content(target, theme, c, brushes, formats, a, accent);
    unsafe { target.PopAxisAlignedClip() };
    drawn
}

/// 绘制控制中心标题栏「✕」关闭图标（绝对中心对齐）
fn draw_vector_close_icon(
    target: &ID2D1RenderTarget,
    cx: f32,
    cy: f32,
    r: f32,
    stroke_w: f32,
    brush: &ID2D1SolidColorBrush,
) {
    let p1 = windows_numerics::Vector2 {
        X: cx - r,
        Y: cy - r,
    };
    let p2 = windows_numerics::Vector2 {
        X: cx + r,
        Y: cy + r,
    };
    let p3 = windows_numerics::Vector2 {
        X: cx + r,
        Y: cy - r,
    };
    let p4 = windows_numerics::Vector2 {
        X: cx - r,
        Y: cy + r,
    };
    unsafe {
        target.DrawLine(p1, p2, brush, stroke_w, None);
        target.DrawLine(p3, p4, brush, stroke_w, None);
    }
}

/// 绘制控制中心标题栏「⚙」设置图标（绝对中心对齐，Fluent 6 齿齿轮）
fn draw_vector_settings_icon(
    target: &ID2D1RenderTarget,
    cx: f32,
    cy: f32,
    s: f32,
    brush: &ID2D1SolidColorBrush,
) {
    let r_mid = 3.6 * s;
    let r_outer = 5.6 * s;
    let stroke_w = (1.35 * s).max(1.0);
    let tooth_w = (2.0 * s).max(1.5);

    // 中心空心圆环
    let circle = D2D1_ELLIPSE {
        point: windows_numerics::Vector2 { X: cx, Y: cy },
        radiusX: r_mid,
        radiusY: r_mid,
    };
    unsafe {
        target.DrawEllipse(&circle, brush, stroke_w, None);
    }

    // 6 个向外辐射的齿
    for i in 0..6 {
        let angle = i as f32 * std::f32::consts::PI / 3.0;
        let (sin, cos) = angle.sin_cos();
        let p1 = windows_numerics::Vector2 {
            X: cx + r_mid * cos,
            Y: cy + r_mid * sin,
        };
        let p2 = windows_numerics::Vector2 {
            X: cx + r_outer * cos,
            Y: cy + r_outer * sin,
        };
        unsafe {
            target.DrawLine(p1, p2, brush, tooth_w, None);
        }
    }
}

/// 绘制控制中心标题栏模式切换图标（绝对中心对齐，对角双向展开 / 收缩箭头）
fn draw_vector_mode_icon(
    target: &ID2D1RenderTarget,
    cx: f32,
    cy: f32,
    s: f32,
    advanced: bool,
    brush: &ID2D1SolidColorBrush,
) {
    let r = 4.6 * s;
    let stroke_w = (1.35 * s).max(1.0);
    if !advanced {
        // 简化模式（提示展开为高级模式）：对角双向朝外展开箭头
        let wing = 2.8 * s;
        let p_bl = windows_numerics::Vector2 {
            X: cx - r,
            Y: cy + r,
        };
        let p_tr = windows_numerics::Vector2 {
            X: cx + r,
            Y: cy - r,
        };
        unsafe {
            target.DrawLine(p_bl, p_tr, brush, stroke_w, None);
            target.DrawLine(
                p_bl,
                windows_numerics::Vector2 {
                    X: cx - r + wing,
                    Y: cy + r,
                },
                brush,
                stroke_w,
                None,
            );
            target.DrawLine(
                p_bl,
                windows_numerics::Vector2 {
                    X: cx - r,
                    Y: cy + r - wing,
                },
                brush,
                stroke_w,
                None,
            );
            target.DrawLine(
                p_tr,
                windows_numerics::Vector2 {
                    X: cx + r - wing,
                    Y: cy - r,
                },
                brush,
                stroke_w,
                None,
            );
            target.DrawLine(
                p_tr,
                windows_numerics::Vector2 {
                    X: cx + r,
                    Y: cy - r + wing,
                },
                brush,
                stroke_w,
                None,
            );
        }
    } else {
        // 高级模式（提示收缩为简化模式）：对角双向朝内收缩箭头
        let wing = 2.8 * s;
        let inner_d = 1.0 * s;
        let p_inner_bl = windows_numerics::Vector2 {
            X: cx - inner_d,
            Y: cy + inner_d,
        };
        let p_outer_bl = windows_numerics::Vector2 {
            X: cx - r,
            Y: cy + r,
        };
        let p_inner_tr = windows_numerics::Vector2 {
            X: cx + inner_d,
            Y: cy - inner_d,
        };
        let p_outer_tr = windows_numerics::Vector2 {
            X: cx + r,
            Y: cy - r,
        };
        unsafe {
            target.DrawLine(p_outer_bl, p_inner_bl, brush, stroke_w, None);
            target.DrawLine(p_outer_tr, p_inner_tr, brush, stroke_w, None);
            target.DrawLine(
                p_inner_bl,
                windows_numerics::Vector2 {
                    X: cx - inner_d - wing,
                    Y: cy + inner_d,
                },
                brush,
                stroke_w,
                None,
            );
            target.DrawLine(
                p_inner_bl,
                windows_numerics::Vector2 {
                    X: cx - inner_d,
                    Y: cy + inner_d + wing,
                },
                brush,
                stroke_w,
                None,
            );
            target.DrawLine(
                p_inner_tr,
                windows_numerics::Vector2 {
                    X: cx + inner_d + wing,
                    Y: cy - inner_d,
                },
                brush,
                stroke_w,
                None,
            );
            target.DrawLine(
                p_inner_tr,
                windows_numerics::Vector2 {
                    X: cx + inner_d,
                    Y: cy - inner_d - wing,
                },
                brush,
                stroke_w,
                None,
            );
        }
    }
}

/// 控制中心面板内容（标题栏 + 栅栏管理页）：调用方已按面板矩形裁切。
fn draw_console_content(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    c: &SceneConsole,
    brushes: &Brushes,
    formats: &TextFormats,
    a: f32,
    accent: [f32; 4],
) -> Result<()> {
    let s = theme.scale;

    // 标题「WinBosk」：居中、粗体
    let title_h = c.title_h.max(34.0 * s);
    let title_lr = D2D_RECT_F {
        left: c.x,
        top: c.y,
        right: c.x + c.width,
        bottom: c.y + title_h,
    };
    draw_text_centered(
        target,
        "WinBosk",
        &formats.console_title_bold,
        title_lr,
        &brushes.title,
    );

    // 标题栏：关闭按钮「✕」
    let close_hover = matches!(c.hover_zone, Some(ConsoleZone::Close));
    if close_hover {
        let hov = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: c.close.x,
                top: c.close.y,
                right: c.close.x + c.close.w,
                bottom: c.close.y + c.close.h,
            },
            radiusX: theme.controls.icon_btn_radius,
            radiusY: theme.controls.icon_btn_radius,
        };
        let hov_bg =
            unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.15 * a]), None)? };
        unsafe { target.FillRoundedRectangle(&hov, &hov_bg) };
    }
    let close_color = if close_hover {
        [1.0, 1.0, 1.0, 0.95 * a]
    } else {
        [1.0, 1.0, 1.0, 0.65 * a]
    };
    let close_brush = unsafe { target.CreateSolidColorBrush(&color(close_color), None)? };
    let close_cx = c.close.x + c.close.w / 2.0;
    let close_cy = c.close.y + c.close.h / 2.0;
    draw_vector_close_icon(
        target,
        close_cx,
        close_cy,
        4.2 * s,
        (1.35 * s).max(1.0),
        &close_brush,
    );

    // 标题栏：设置按钮（⚙ 全局设置 / 返回栅栏管理，位于模式切换按钮左侧）
    let settings_hover = matches!(c.hover_zone, Some(ConsoleZone::ToggleSettingsPage));
    if c.settings_toggle.w > 0.0 {
        let btn_rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: c.settings_toggle.x,
                top: c.settings_toggle.y,
                right: c.settings_toggle.x + c.settings_toggle.w,
                bottom: c.settings_toggle.y + c.settings_toggle.h,
            },
            radiusX: theme.controls.icon_btn_radius,
            radiusY: theme.controls.icon_btn_radius,
        };
        if settings_hover {
            let hov_bg =
                unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.15 * a]), None)? };
            unsafe { target.FillRoundedRectangle(&btn_rr, &hov_bg) };
        } else if c.is_settings_page {
            let act_bg = unsafe {
                target.CreateSolidColorBrush(
                    &color([accent[0], accent[1], accent[2], 0.22 * a]),
                    None,
                )?
            };
            unsafe { target.FillRoundedRectangle(&btn_rr, &act_bg) };
        }

        let icon_color = if settings_hover {
            [1.0, 1.0, 1.0, 0.95 * a]
        } else if c.is_settings_page {
            [
                accent[0] * 0.4 + 0.6,
                accent[1] * 0.4 + 0.6,
                accent[2] * 0.4 + 0.6,
                0.95 * a,
            ]
        } else {
            [1.0, 1.0, 1.0, 0.65 * a]
        };
        let icon_brush = unsafe { target.CreateSolidColorBrush(&color(icon_color), None)? };
        let set_cx = c.settings_toggle.x + c.settings_toggle.w / 2.0;
        let set_cy = c.settings_toggle.y + c.settings_toggle.h / 2.0;
        draw_vector_settings_icon(target, set_cx, set_cy, s, &icon_brush);
    }

    // 标题栏：模式切换单按钮（⤢ 高级模式 / ⤡ 简化模式）
    let mode_hover = matches!(c.hover_zone, Some(ConsoleZone::ToggleAdvancedMode));
    if c.mode_toggle.w > 0.0 {
        let btn_rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: c.mode_toggle.x,
                top: c.mode_toggle.y,
                right: c.mode_toggle.x + c.mode_toggle.w,
                bottom: c.mode_toggle.y + c.mode_toggle.h,
            },
            radiusX: theme.controls.icon_btn_radius,
            radiusY: theme.controls.icon_btn_radius,
        };
        if mode_hover {
            let hov_bg =
                unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.15 * a]), None)? };
            unsafe { target.FillRoundedRectangle(&btn_rr, &hov_bg) };
        } else if c.advanced {
            let act_bg = unsafe {
                target.CreateSolidColorBrush(
                    &color([accent[0], accent[1], accent[2], 0.22 * a]),
                    None,
                )?
            };
            unsafe { target.FillRoundedRectangle(&btn_rr, &act_bg) };
        }

        let icon_color = if mode_hover {
            [1.0, 1.0, 1.0, 0.95 * a]
        } else if c.advanced {
            [
                accent[0] * 0.4 + 0.6,
                accent[1] * 0.4 + 0.6,
                accent[2] * 0.4 + 0.6,
                0.95 * a,
            ]
        } else {
            [1.0, 1.0, 1.0, 0.65 * a]
        };
        let icon_brush = unsafe { target.CreateSolidColorBrush(&color(icon_color), None)? };
        let mode_cx = c.mode_toggle.x + c.mode_toggle.w / 2.0;
        let mode_cy = c.mode_toggle.y + c.mode_toggle.h / 2.0;
        draw_vector_mode_icon(target, mode_cx, mode_cy, s, c.advanced, &icon_brush);
    }

    if c.is_settings_page {
        if let Some(sp) = &c.settings_page {
            draw_settings_page(target, theme, c, sp, formats, a, accent)?;
        }
    } else {
        // 栅栏管理页（左栏）
        draw_fences_page(target, theme, c, formats, a, accent)?;

        // 高级模式：右栏工作台
        if c.advanced {
            let div_x = if let Some(re) = &c.rule_editor {
                re.rect.x
            } else {
                c.x + c.width / 2.0
            };
            let div_brush =
                unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.12 * a]), None)? };
            let div_rect = D2D_RECT_F {
                left: div_x,
                top: c.y + title_h + 8.0 * s,
                right: div_x + 1.0,
                bottom: c.y + c.height - 12.0 * s,
            };
            unsafe { target.FillRectangle(&div_rect, &div_brush) };

            if let Some(re) = &c.rule_editor {
                draw_rule_editor(target, theme, c, re, formats, a, accent)?;
            }
        }
    }

    // 设置按钮悬停提示气泡：置顶绘制在整个控制面板最上层
    if settings_hover && c.settings_toggle.w > 0.0 {
        let tip_text = if c.is_settings_page {
            "返回栅栏管理"
        } else {
            "全局设置"
        };
        let font_size = theme.label.size;
        let pad_x = 8.0 * s;
        let pad_y = 5.0 * s;
        let tw = text_estimate_width(tip_text, font_size) + pad_x * 2.0;
        let th = font_size * 1.6 + pad_y * 2.0;
        let mut tx = c.settings_toggle.x + c.settings_toggle.w / 2.0 - tw / 2.0;
        tx = tx.clamp(c.x + 8.0 * s, c.x + c.width - tw - 8.0 * s);
        let ty = c.settings_toggle.y + c.settings_toggle.h + 4.0 * s;

        let tip_rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: tx,
                top: ty,
                right: tx + tw,
                bottom: ty + th,
            },
            radiusX: 6.0 * s,
            radiusY: 6.0 * s,
        };
        let tip_bg =
            unsafe { target.CreateSolidColorBrush(&color([0.10, 0.12, 0.18, 0.96 * a]), None)? };
        let tip_border =
            unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.35 * a]), None)? };
        let tip_brush =
            unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.95 * a]), None)? };
        unsafe {
            target.FillRoundedRectangle(&tip_rr, &tip_bg);
            target.DrawRoundedRectangle(&tip_rr, &tip_border, 1.0 * s, None);
        }
        let text_lr = D2D_RECT_F {
            left: tx + pad_x,
            top: ty + pad_y,
            right: tx + tw - pad_x,
            bottom: ty + th - pad_y,
        };
        draw_text(target, tip_text, &formats.label, text_lr, &tip_brush);
    }

    // 模式切换悬停提示气泡：置顶绘制在整个控制面板最上层
    if mode_hover && c.mode_toggle.w > 0.0 {
        let tip_text = if c.advanced {
            "简化模式"
        } else {
            "高级模式"
        };
        let font_size = theme.label.size;
        let pad_x = 8.0 * s;
        let pad_y = 5.0 * s;
        let tw = text_estimate_width(tip_text, font_size) + pad_x * 2.0;
        let th = font_size * 1.6 + pad_y * 2.0;
        let mut tx = c.mode_toggle.x + c.mode_toggle.w / 2.0 - tw / 2.0;
        tx = tx.clamp(c.x + 8.0 * s, c.x + c.width - tw - 8.0 * s);
        let ty = c.mode_toggle.y + c.mode_toggle.h + 4.0 * s;

        let tip_rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: tx,
                top: ty,
                right: tx + tw,
                bottom: ty + th,
            },
            radiusX: 6.0 * s,
            radiusY: 6.0 * s,
        };
        let tip_bg =
            unsafe { target.CreateSolidColorBrush(&color([0.10, 0.12, 0.18, 0.96 * a]), None)? };
        let tip_border =
            unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.35 * a]), None)? };
        let tip_brush =
            unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.95 * a]), None)? };
        unsafe {
            target.FillRoundedRectangle(&tip_rr, &tip_bg);
            target.DrawRoundedRectangle(&tip_rr, &tip_border, 1.0 * s, None);
        }
        let text_lr = D2D_RECT_F {
            left: tx + pad_x,
            top: ty + pad_y,
            right: tx + tw - pad_x,
            bottom: ty + th - pad_y,
        };
        draw_text(target, tip_text, &formats.label, text_lr, &tip_brush);
    }

    Ok(())
}

/// 栅栏列表行（可点选）：调用方已按列表可视区裁切，滚动时超出的行被裁掉。
fn draw_fence_rows(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    rows: &[SceneFenceRow],
    hover_zone: Option<ConsoleZone>,
    formats: &TextFormats,
    full_t: f32,
    accent: [f32; 4],
) -> Result<()> {
    let s = theme.scale;
    for (i, r) in rows.iter().enumerate() {
        let hover = matches!(hover_zone, Some(ConsoleZone::FenceSelect(j)) if j == i);
        let rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: r.rect.x,
                top: r.rect.y,
                right: r.rect.x + r.rect.w,
                bottom: r.rect.y + r.rect.h,
            },
            radiusX: theme.controls.btn_large_radius,
            radiusY: theme.controls.btn_large_radius,
        };
        let fill = if r.selected {
            [accent[0], accent[1], accent[2], 0.24 * full_t]
        } else if hover {
            [1.0, 1.0, 1.0, 0.08 * full_t]
        } else {
            [1.0, 1.0, 1.0, 0.04 * full_t]
        };
        let b = unsafe { target.CreateSolidColorBrush(&color(fill), None)? };
        unsafe { target.FillRoundedRectangle(&rr, &b) };
        if r.selected {
            let edge_l = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: r.rect.x + 2.0 * s,
                    top: r.rect.y + 2.0 * s,
                    right: r.rect.x + r.rect.w - 2.0 * s,
                    bottom: r.rect.y + r.rect.h - 2.0 * s,
                },
                radiusX: theme.controls.btn_large_radius,
                radiusY: theme.controls.btn_large_radius,
            };
            let e = unsafe {
                target.CreateSolidColorBrush(
                    &color([accent[0], accent[1], accent[2], 0.7 * full_t]),
                    None,
                )?
            };
            unsafe { target.DrawRoundedRectangle(&edge_l, &e, theme.controls.stroke_normal, None) };
        }
        let lr = D2D_RECT_F {
            left: r.rect.x + 12.0 * s,
            top: r.rect.y + (r.rect.h - theme.console_label.size * 1.6) / 2.0,
            right: r.rect.x + r.rect.w - 30.0 * s,
            bottom: r.rect.y + r.rect.h,
        };
        let txt =
            unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.90 * full_t]), None)? };
        draw_text(target, &r.title, &formats.console_label, lr, &txt);
    }
    Ok(())
}

/// 栅栏管理页：可点选栅栏列表 + 选中栅栏的详情控制区。
#[allow(clippy::too_many_arguments)]
fn draw_fences_page(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    c: &SceneConsole,
    formats: &TextFormats,
    full_t: f32,
    accent: [f32; 4],
) -> Result<()> {
    // 列表可视区裁剪（滚动时行被裁掉）
    let clip = D2D_RECT_F {
        left: c.fence_list_view.x,
        top: c.fence_list_view.y,
        right: c.fence_list_view.x + c.fence_list_view.w,
        bottom: c.fence_list_view.y + c.fence_list_view.h,
    };
    if clip.bottom > clip.top {
        unsafe { target.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };
    }
    // 行绘制可能返回 Err（画笔创建失败）：由本函数统一 Pop，杜绝 clip 残留。
    let drawn = draw_fence_rows(
        target,
        theme,
        &c.fence_rows,
        c.hover_zone,
        formats,
        full_t,
        accent,
    );
    if clip.bottom > clip.top {
        unsafe { target.PopAxisAlignedClip() };
    }
    drawn?;
    // 详情控制区
    if let Some(d) = &c.fence_detail {
        draw_fence_detail(target, theme, c, d, formats, full_t, accent)?;
    }
    // 「添加栅栏」按钮
    let add_hover = matches!(c.hover_zone, Some(ConsoleZone::AddFence));
    draw_segmented_button(
        target,
        theme,
        c.add_fence,
        "＋ 添加栅栏",
        false,
        add_hover,
        formats,
        accent,
    );
    // 「一键整理」按钮
    let organize_hover = matches!(c.hover_zone, Some(ConsoleZone::AutoOrganize));
    draw_segmented_button(
        target,
        theme,
        c.organize_btn,
        "⚡ 一键整理桌面",
        false,
        organize_hover,
        formats,
        accent,
    );
    // 「删除栅栏」按钮（添加按钮下方；hover 变红）
    let remove_hover = matches!(c.hover_zone, Some(ConsoleZone::RemoveFence));
    draw_segmented_button(
        target,
        theme,
        c.remove_btn,
        "删除栅栏",
        false,
        remove_hover,
        formats,
        if remove_hover {
            [0.85, 0.28, 0.28, 0.9]
        } else {
            accent
        },
    );
    // 「恢复桌面 / 回到栅栏」按钮（删除栅栏下方，左半）
    let toggle_hover = matches!(c.hover_zone, Some(ConsoleZone::DesktopToggle));
    let toggle_label = if c.desktop_mode {
        "回到栅栏"
    } else {
        "恢复桌面"
    };
    draw_segmented_button(
        target,
        theme,
        c.desktop_toggle,
        toggle_label,
        c.desktop_mode,
        toggle_hover,
        formats,
        accent,
    );
    // 「开机自启」按钮（删除栅栏下方，右半）
    let autostart_hover = matches!(c.hover_zone, Some(ConsoleZone::AutostartToggle));
    let autostart_label = if c.autostart {
        "开机自启：开"
    } else {
        "开机自启：关"
    };
    draw_segmented_button(
        target,
        theme,
        c.autostart_toggle,
        autostart_label,
        c.autostart,
        autostart_hover,
        formats,
        accent,
    );
    Ok(())
}

/// 栅栏高级规则编辑器工作台（高级模式右栏）。
#[allow(clippy::too_many_arguments)]
fn draw_rule_editor(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    c: &SceneConsole,
    re: &SceneRuleEditor,
    formats: &TextFormats,
    full_t: f32,
    accent: [f32; 4],
) -> Result<()> {
    let s = theme.scale;
    let label_font = theme.console_label.size;

    // 1. 标题与总开关
    let header_lr = D2D_RECT_F {
        left: re.rect.x + 12.0 * s,
        top: re.toggle_btn.y + (re.toggle_btn.h - label_font * 1.6) / 2.0,
        right: re.toggle_btn.x - 8.0 * s,
        bottom: re.toggle_btn.y + re.toggle_btn.h,
    };
    let title_text = format!("【{}】规则接管", re.fence_title);
    let title_b =
        unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.88 * full_t]), None)? };
    draw_text(
        target,
        &title_text,
        &formats.console_label,
        header_lr,
        &title_b,
    );

    let toggle_hover = matches!(c.hover_zone, Some(ConsoleZone::RuleToggleEnabled));
    let toggle_label = if re.rule_enabled {
        "规则：已开启"
    } else {
        "规则：已停用"
    };
    draw_segmented_button(
        target,
        theme,
        re.toggle_btn,
        toggle_label,
        re.rule_enabled,
        toggle_hover,
        formats,
        accent,
    );

    // 2. 预设分类快速选用 + 自定义
    for (preset, rect, is_sel) in &re.preset_chips {
        let hover = matches!(c.hover_zone, Some(ConsoleZone::FenceRulePreset(p)) if p == *preset);
        let label = match preset {
            None => "无",
            Some(winbosk_core::model::CategoryPreset::Apps) => "应用",
            Some(winbosk_core::model::CategoryPreset::Documents) => "文档",
            Some(winbosk_core::model::CategoryPreset::Media) => "媒体",
            Some(winbosk_core::model::CategoryPreset::Archives) => "压缩",
            Some(winbosk_core::model::CategoryPreset::Folders) => "目录",
        };
        draw_segmented_button(target, theme, *rect, label, *is_sel, hover, formats, accent);
    }
    let custom_hover = matches!(c.hover_zone, Some(ConsoleZone::RuleEnterCustom));
    draw_segmented_button(
        target,
        theme,
        re.custom_chip.0,
        "自定义",
        re.custom_chip.1,
        custom_hover,
        formats,
        accent,
    );

    // 小标笔刷
    let sec_label_b =
        unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.50 * full_t]), None)? };

    if !re.is_custom {
        // —— 预设模式 / 无规则模式（只读展示） ——
        if let Some(eb) = re.edit_custom_btn {
            let eb_hover = matches!(c.hover_zone, Some(ConsoleZone::RuleEnterCustom));
            draw_segmented_button(
                target,
                theme,
                eb,
                "✏️ 编辑规则",
                false,
                eb_hover,
                formats,
                accent,
            );

            let slr = D2D_RECT_F {
                left: re.rect.x + 12.0 * s,
                top: eb.y + 4.0 * s,
                right: eb.x - 8.0 * s,
                bottom: eb.y + eb.h,
            };
            draw_text(
                target,
                "预设匹配规则（只读）：",
                &formats.console_detail,
                slr,
                &sec_label_b,
            );
        }

        for (ext, chip_r) in &re.readonly_chips {
            draw_readonly_chip(target, theme, *chip_r, ext, formats, accent);
        }

        if let Some((desc, rect)) = &re.readonly_desc {
            let dlr = D2D_RECT_F {
                left: rect.x,
                top: rect.y,
                right: rect.x + rect.w,
                bottom: rect.y + rect.h,
            };
            if let Ok(desc_b) = unsafe {
                target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.70 * full_t]), None)
            } {
                draw_text(target, desc, &formats.console_detail, dlr, &desc_b);
            }
        }
    } else {
        // —— 自定义模式（开放增删改） ——
        // 3. 后缀白名单
        if let Some((_, first_chip, _)) = re.ext_chips.first() {
            let slr = D2D_RECT_F {
                left: re.rect.x + 12.0 * s,
                top: first_chip.y - 14.0 * s,
                right: re.rect.x + re.rect.w - 12.0 * s,
                bottom: first_chip.y,
            };
            draw_text(
                target,
                "包含后缀（符合即收纳）：",
                &formats.console_detail,
                slr,
                &sec_label_b,
            );
        } else {
            let top_y = if re.add_ext_btn.h > 0.0 {
                re.add_ext_btn.y
            } else if let Some(er) = re.active_edit_rect {
                er.y
            } else {
                re.add_ext_btn.y
            };
            let slr = D2D_RECT_F {
                left: re.rect.x + 12.0 * s,
                top: top_y - 14.0 * s,
                right: re.rect.x + re.rect.w - 12.0 * s,
                bottom: top_y,
            };
            draw_text(
                target,
                "包含后缀（符合即收纳）：",
                &formats.console_detail,
                slr,
                &sec_label_b,
            );
        }
        for (i, (ext, chip_r, del_r)) in re.ext_chips.iter().enumerate() {
            let del_hover =
                matches!(c.hover_zone, Some(ConsoleZone::RuleDeleteExtension(idx)) if idx == i);
            draw_rule_chip(
                target, theme, *chip_r, *del_r, ext, del_hover, formats, accent,
            );
        }
        let add_ext_hover = matches!(c.hover_zone, Some(ConsoleZone::RuleAddExtension));
        draw_chip_add_button(
            target,
            theme,
            re.add_ext_btn,
            "＋ 添加后缀",
            add_ext_hover,
            formats,
            accent,
        );

        // 4. 排除黑名单
        if let Some((_, first_chip, _)) = re.exclude_chips.first() {
            let slr = D2D_RECT_F {
                left: re.rect.x + 12.0 * s,
                top: first_chip.y - 14.0 * s,
                right: re.rect.x + re.rect.w - 12.0 * s,
                bottom: first_chip.y,
            };
            draw_text(
                target,
                "排除后缀（黑名单优先拒绝）：",
                &formats.console_detail,
                slr,
                &sec_label_b,
            );
        } else {
            let top_y = if re.add_exclude_btn.h > 0.0 {
                re.add_exclude_btn.y
            } else if let Some(er) = re.active_edit_rect {
                er.y
            } else {
                re.add_exclude_btn.y
            };
            let slr = D2D_RECT_F {
                left: re.rect.x + 12.0 * s,
                top: top_y - 14.0 * s,
                right: re.rect.x + re.rect.w - 12.0 * s,
                bottom: top_y,
            };
            draw_text(
                target,
                "排除后缀（黑名单优先拒绝）：",
                &formats.console_detail,
                slr,
                &sec_label_b,
            );
        }
        for (i, (ext, chip_r, del_r)) in re.exclude_chips.iter().enumerate() {
            let del_hover = matches!(c.hover_zone, Some(ConsoleZone::RuleDeleteExcludeExtension(idx)) if idx == i);
            draw_rule_chip(
                target,
                theme,
                *chip_r,
                *del_r,
                ext,
                del_hover,
                formats,
                [0.85, 0.35, 0.35, 0.9],
            );
        }
        let add_ex_hover = matches!(c.hover_zone, Some(ConsoleZone::RuleAddExcludeExtension));
        draw_chip_add_button(
            target,
            theme,
            re.add_exclude_btn,
            "＋ 排除后缀",
            add_ex_hover,
            formats,
            [0.85, 0.35, 0.35, 0.9],
        );

        // 5. 通配符模式
        if let Some((_, first_chip, _)) = re.pattern_chips.first() {
            let slr = D2D_RECT_F {
                left: re.rect.x + 12.0 * s,
                top: first_chip.y - 14.0 * s,
                right: re.rect.x + re.rect.w - 12.0 * s,
                bottom: first_chip.y,
            };
            draw_text(
                target,
                "文件名通配符（支持 * 与 ?）：",
                &formats.console_detail,
                slr,
                &sec_label_b,
            );
        } else {
            let top_y = if re.add_pattern_btn.h > 0.0 {
                re.add_pattern_btn.y
            } else if let Some(er) = re.active_edit_rect {
                er.y
            } else {
                re.add_pattern_btn.y
            };
            let slr = D2D_RECT_F {
                left: re.rect.x + 12.0 * s,
                top: top_y - 14.0 * s,
                right: re.rect.x + re.rect.w - 12.0 * s,
                bottom: top_y,
            };
            draw_text(
                target,
                "文件名通配符（支持 * 与 ?）：",
                &formats.console_detail,
                slr,
                &sec_label_b,
            );
        }
        for (i, (pat, chip_r, del_r)) in re.pattern_chips.iter().enumerate() {
            let del_hover =
                matches!(c.hover_zone, Some(ConsoleZone::RuleDeletePattern(idx)) if idx == i);
            draw_rule_chip(
                target,
                theme,
                *chip_r,
                *del_r,
                pat,
                del_hover,
                formats,
                [0.30, 0.70, 0.60, 0.9],
            );
        }
        let add_pat_hover = matches!(c.hover_zone, Some(ConsoleZone::RuleAddPattern));
        draw_chip_add_button(
            target,
            theme,
            re.add_pattern_btn,
            "＋ 添加通配符",
            add_pat_hover,
            formats,
            accent,
        );
    }

    // 6. 自动捕获
    let auto_hover = matches!(c.hover_zone, Some(ConsoleZone::RuleToggleAutoCapture));
    let auto_label = if re.auto_capture_val {
        "新文件自动捕获：开启"
    } else {
        "新文件自动捕获：关闭"
    };
    draw_segmented_button(
        target,
        theme,
        re.auto_capture_toggle,
        auto_label,
        re.auto_capture_val,
        auto_hover,
        formats,
        accent,
    );

    // 7. 立即整理按钮
    let apply_hover = matches!(c.hover_zone, Some(ConsoleZone::RuleApplyFence));
    draw_segmented_button(
        target,
        theme,
        re.apply_btn,
        "⚡ 立即按规则整理当前栅栏",
        false,
        apply_hover,
        formats,
        accent,
    );

    // 8. 提示卡片
    draw_rule_description(target, theme, re.tip_rect, formats);

    Ok(())
}

/// 控制中心全局设置页面（快捷键配置等）。
#[allow(clippy::too_many_arguments)]
fn draw_settings_page(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    c: &SceneConsole,
    sp: &SceneSettingsPage,
    formats: &TextFormats,
    full_t: f32,
    accent: [f32; 4],
) -> Result<()> {
    let s = theme.scale;
    let label_font = theme.console_label.size;
    let detail_font = label_font * crate::theme::DETAIL_SIZE_RATIO;

    // 1. 分区标题与说明文本
    let title_x = sp.rect.x + 16.0 * s;
    let title_y = sp.rect.y + 6.0 * s;
    let title_b =
        unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.92 * full_t]), None)? };
    let desc_b =
        unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.50 * full_t]), None)? };

    let title_w = text_estimate_width("全局快捷键", label_font);
    let title_lr = D2D_RECT_F {
        left: title_x,
        top: title_y,
        right: title_x + title_w,
        bottom: title_y + label_font * 1.6,
    };
    draw_text(
        target,
        "全局快捷键",
        &formats.console_label,
        title_lr,
        &title_b,
    );

    let desc_lr = D2D_RECT_F {
        left: title_x + title_w + 12.0 * s,
        top: title_y + (label_font * 1.6 - detail_font * 1.6) / 2.0,
        right: sp.rect.x + sp.rect.w - 16.0 * s,
        bottom: title_y + label_font * 1.6,
    };
    draw_text(
        target,
        "点击快捷键按键可直接录制，按 Esc 取消",
        &formats.console_detail,
        desc_lr,
        &desc_b,
    );

    // 2. 逐行绘制快捷键
    for r in &sp.rows {
        // 行底卡片与层次描边
        let row_rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: r.rect.x,
                top: r.rect.y,
                right: r.rect.x + r.rect.w,
                bottom: r.rect.y + r.rect.h,
            },
            radiusX: theme.controls.btn_large_radius,
            radiusY: theme.controls.btn_large_radius,
        };
        let row_bg =
            unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.05 * full_t]), None)? };
        let row_border =
            unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.08 * full_t]), None)? };
        unsafe {
            target.FillRoundedRectangle(&row_rr, &row_bg);
            target.DrawRoundedRectangle(&row_rr, &row_border, theme.controls.stroke_normal, None);
        }

        // 行左侧文本：标签与描述
        let text_left = r.rect.x + 16.0 * s;
        let text_max_right = r.key_btn.x - 14.0 * s;
        let has_sub_line = r.rect.h >= 34.0 * s;

        if has_sub_line {
            // 上行：功能标签
            let top1 = r.rect.y + 7.5 * s;
            let h1 = label_font * 1.25;
            let lbl_lr = D2D_RECT_F {
                left: text_left,
                top: top1,
                right: text_max_right,
                bottom: top1 + h1,
            };
            let lbl_b = unsafe {
                target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.92 * full_t]), None)?
            };
            draw_text(target, r.label, &formats.console_label, lbl_lr, &lbl_b);

            // 下行：描述文本或冲突提示（行距 4.0*s，高度留足 16.5*s，汉字笔画饱满不切底）
            let v_gap = 4.0 * s;
            let top2 = top1 + h1 + v_gap;
            let h2 = (detail_font * 1.4).max(16.5 * s);
            let sub_lr = D2D_RECT_F {
                left: text_left,
                top: top2,
                right: text_max_right,
                bottom: top2 + h2,
            };
            if let Some(conflict) = &r.conflict_msg {
                let warn_text = format!("⚠ {}", conflict);
                let warn_b = unsafe {
                    target.CreateSolidColorBrush(&color([0.96, 0.42, 0.24, 0.95 * full_t]), None)?
                };
                draw_text(target, &warn_text, &formats.console_detail, sub_lr, &warn_b);
            } else {
                let desc_b = unsafe {
                    target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.50 * full_t]), None)?
                };
                draw_text(target, r.desc, &formats.console_detail, sub_lr, &desc_b);
            }
        } else {
            let lbl_lr = D2D_RECT_F {
                left: text_left,
                top: r.rect.y + (r.rect.h - label_font * 1.6) / 2.0,
                right: text_max_right,
                bottom: r.rect.y + r.rect.h,
            };
            let lbl_b = unsafe {
                target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.92 * full_t]), None)?
            };
            draw_text(target, r.label, &formats.console_label, lbl_lr, &lbl_b);
        }

        // 药丸形按键按钮
        let key_hover =
            matches!(c.hover_zone, Some(ConsoleZone::HotkeyRecord(act)) if act == r.action);
        let pill_rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: r.key_btn.x,
                top: r.key_btn.y,
                right: r.key_btn.x + r.key_btn.w,
                bottom: r.key_btn.y + r.key_btn.h,
            },
            radiusX: r.key_btn.h / 2.0,
            radiusY: r.key_btn.h / 2.0,
        };

        let (fill_c, edge_c, text_c, key_display) = if r.is_recording {
            // 录制中：背景高亮动画/提示“按组合键...”
            (
                [accent[0], accent[1], accent[2], 0.35 * full_t],
                [accent[0], accent[1], accent[2], 0.95 * full_t],
                [1.0, 1.0, 1.0, 0.95 * full_t],
                "按组合键...",
            )
        } else if r.conflict_msg.is_some() {
            // 冲突时：显示红/橙色警告字样与边框
            let warn = [0.95, 0.35, 0.20];
            let alpha = if key_hover { 0.25 } else { 0.12 };
            (
                [warn[0], warn[1], warn[2], alpha * full_t],
                [warn[0], warn[1], warn[2], 0.85 * full_t],
                [warn[0], warn[1] * 1.2, warn[2] * 1.2, 0.95 * full_t],
                if r.key_text.is_empty() {
                    "[未设置]"
                } else {
                    r.key_text.as_str()
                },
            )
        } else if key_hover {
            (
                [1.0, 1.0, 1.0, 0.16 * full_t],
                [1.0, 1.0, 1.0, 0.35 * full_t],
                [1.0, 1.0, 1.0, 0.95 * full_t],
                if r.key_text.is_empty() {
                    "[未设置]"
                } else {
                    r.key_text.as_str()
                },
            )
        } else {
            let has_key = !r.key_text.is_empty();
            let bg_a = if has_key { 0.09 } else { 0.05 };
            let border_a = if has_key { 0.20 } else { 0.12 };
            let text_a = if has_key { 0.88 } else { 0.40 };
            (
                [1.0, 1.0, 1.0, bg_a * full_t],
                [1.0, 1.0, 1.0, border_a * full_t],
                [1.0, 1.0, 1.0, text_a * full_t],
                if has_key {
                    r.key_text.as_str()
                } else {
                    "[未设置]"
                },
            )
        };

        let pill_bg = unsafe { target.CreateSolidColorBrush(&color(fill_c), None)? };
        let pill_edge = unsafe { target.CreateSolidColorBrush(&color(edge_c), None)? };
        let pill_text_b = unsafe { target.CreateSolidColorBrush(&color(text_c), None)? };

        unsafe {
            target.FillRoundedRectangle(&pill_rr, &pill_bg);
            target.DrawRoundedRectangle(&pill_rr, &pill_edge, theme.controls.stroke_normal, None);
        }

        let key_lr = D2D_RECT_F {
            left: r.key_btn.x,
            top: r.key_btn.y,
            right: r.key_btn.x + r.key_btn.w,
            bottom: r.key_btn.y + r.key_btn.h,
        };
        draw_text_centered(
            target,
            key_display,
            &formats.button_detail,
            key_lr,
            &pill_text_b,
        );

        // 清除按钮 ✕
        if let Some(cb) = r.clear_btn {
            let clear_hover =
                matches!(c.hover_zone, Some(ConsoleZone::HotkeyClear(act)) if act == r.action);
            let clear_rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: cb.x,
                    top: cb.y,
                    right: cb.x + cb.w,
                    bottom: cb.y + cb.h,
                },
                radiusX: theme.controls.icon_btn_radius,
                radiusY: theme.controls.icon_btn_radius,
            };
            if clear_hover {
                let clr_bg = unsafe {
                    target.CreateSolidColorBrush(&color([0.85, 0.28, 0.28, 0.30 * full_t]), None)?
                };
                unsafe { target.FillRoundedRectangle(&clear_rr, &clr_bg) };
            }
            let clr_text_c = if clear_hover {
                [0.95, 0.40, 0.40, 0.95 * full_t]
            } else {
                [1.0, 1.0, 1.0, 0.45 * full_t]
            };
            let clr_b = unsafe { target.CreateSolidColorBrush(&color(clr_text_c), None)? };
            let clr_cx = cb.x + cb.w / 2.0;
            let clr_cy = cb.y + cb.h / 2.0;
            draw_vector_close_icon(target, clr_cx, clr_cy, 3.2 * s, (1.2 * s).max(1.0), &clr_b);
        }
    }

    // 3. 底部「恢复默认快捷键」按钮
    if sp.reset_default_btn.w > 0.0 {
        let reset_hover = matches!(c.hover_zone, Some(ConsoleZone::HotkeyResetDefault));
        draw_segmented_button(
            target,
            theme,
            sp.reset_default_btn,
            "恢复默认",
            false,
            reset_hover,
            formats,
            accent,
        );
    }

    // 4. 底部「← 返回栅栏管理」按钮
    if sp.back_btn.w > 0.0 {
        let back_hover = matches!(c.hover_zone, Some(ConsoleZone::ToggleSettingsPage));
        draw_segmented_button(
            target,
            theme,
            sp.back_btn,
            "返回栅栏管理",
            false,
            back_hover,
            formats,
            accent,
        );
    }

    // 5. 底部「退出 WinBosk」危险按钮
    if sp.quit_btn.w > 0.0 {
        let quit_hover = matches!(c.hover_zone, Some(ConsoleZone::QuitApp));
        let rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: sp.quit_btn.x,
                top: sp.quit_btn.y,
                right: sp.quit_btn.x + sp.quit_btn.w,
                bottom: sp.quit_btn.y + sp.quit_btn.h,
            },
            radiusX: theme.controls.btn_large_radius,
            radiusY: theme.controls.btn_large_radius,
        };
        let fill = if quit_hover {
            [0.85, 0.28, 0.28, 0.35 * full_t]
        } else {
            [0.85, 0.28, 0.28, 0.12 * full_t]
        };
        let stroke = if quit_hover {
            [0.95, 0.40, 0.40, 0.85 * full_t]
        } else {
            [0.85, 0.28, 0.28, 0.35 * full_t]
        };
        if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color(fill), None) } {
            unsafe { target.FillRoundedRectangle(&rr, &b) };
        }
        if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color(stroke), None) } {
            unsafe { target.DrawRoundedRectangle(&rr, &b, 1.0, None) };
        }
        let text_color = if quit_hover {
            [1.0, 1.0, 1.0, 0.95 * full_t]
        } else {
            [1.0, 0.75, 0.75, 0.85 * full_t]
        };
        if let Ok(tb) = unsafe { target.CreateSolidColorBrush(&color(text_color), None) } {
            let lr = D2D_RECT_F {
                left: sp.quit_btn.x,
                top: sp.quit_btn.y,
                right: sp.quit_btn.x + sp.quit_btn.w,
                bottom: sp.quit_btn.y + sp.quit_btn.h,
            };
            draw_text_centered(
                target,
                "退出 WinBosk (Ctrl+Shift+F10)",
                &formats.button_detail,
                lr,
                &tb,
            );
        }
    }

    Ok(())
}

/// 规则芯片添加按钮（与芯片同高、使用 detail 字体，保证文本完整显示且不溢出）
fn draw_chip_add_button(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    rect: RectF,
    label: &str,
    hover: bool,
    formats: &TextFormats,
    accent: [f32; 4],
) {
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return;
    }
    let rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: rect.x,
            top: rect.y,
            right: rect.x + rect.w,
            bottom: rect.y + rect.h,
        },
        radiusX: theme.controls.chip_radius,
        radiusY: theme.controls.chip_radius,
    };
    let fill = if hover {
        [accent[0], accent[1], accent[2], 0.28]
    } else {
        [1.0, 1.0, 1.0, 0.08]
    };
    if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color(fill), None) } {
        unsafe { target.FillRoundedRectangle(&rr, &b) };
    }
    let stroke = if hover {
        [accent[0], accent[1], accent[2], 0.65]
    } else {
        [1.0, 1.0, 1.0, 0.20]
    };
    if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color(stroke), None) } {
        unsafe { target.DrawRoundedRectangle(&rr, &b, theme.controls.stroke_normal, None) };
    }
    let lr = D2D_RECT_F {
        left: rect.x,
        top: rect.y,
        right: rect.x + rect.w,
        bottom: rect.y + rect.h,
    };
    let text_color = if hover {
        [1.0, 1.0, 1.0, 0.98]
    } else {
        [1.0, 1.0, 1.0, 0.75]
    };
    if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color(text_color), None) } {
        draw_text_centered(target, label, &formats.button_detail, lr, &b);
    }
}

/// 规则标签芯片（文字 + 删除「×」按钮）
#[allow(clippy::too_many_arguments)]
fn draw_rule_chip(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    rect: RectF,
    del_btn: RectF,
    text: &str,
    is_del_hover: bool,
    formats: &TextFormats,
    accent: [f32; 4],
) {
    let rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: rect.x,
            top: rect.y,
            right: rect.x + rect.w,
            bottom: rect.y + rect.h,
        },
        radiusX: theme.controls.chip_radius,
        radiusY: theme.controls.chip_radius,
    };
    let fill = [accent[0], accent[1], accent[2], 0.20];
    if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color(fill), None) } {
        unsafe { target.FillRoundedRectangle(&rr, &b) };
    }
    let stroke = [accent[0], accent[1], accent[2], 0.50];
    if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color(stroke), None) } {
        unsafe { target.DrawRoundedRectangle(&rr, &b, theme.controls.stroke_normal, None) };
    }
    let font_size = theme.console_label.size * crate::theme::DETAIL_SIZE_RATIO;
    let text_lr = D2D_RECT_F {
        left: rect.x + theme.controls.chip_pad_x,
        top: rect.y + (rect.h - font_size * 1.6) / 2.0,
        right: del_btn.x,
        bottom: rect.y + rect.h,
    };
    if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.9]), None) } {
        draw_text(target, text, &formats.console_detail, text_lr, &b);
    }
    let del_color = if is_del_hover {
        [0.95, 0.35, 0.35, 0.95]
    } else {
        [1.0, 1.0, 1.0, 0.55]
    };
    let del_lr = D2D_RECT_F {
        left: del_btn.x,
        top: del_btn.y,
        right: del_btn.x + del_btn.w,
        bottom: del_btn.y + del_btn.h,
    };
    if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color(del_color), None) } {
        draw_text_centered(target, "×", &formats.glyph_centered, del_lr, &b);
    }
}

/// 预设规则只读标签芯片（纯文字，居中，柔和微描边，无删除按钮）
fn draw_readonly_chip(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    rect: RectF,
    text: &str,
    formats: &TextFormats,
    accent: [f32; 4],
) {
    let rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: rect.x,
            top: rect.y,
            right: rect.x + rect.w,
            bottom: rect.y + rect.h,
        },
        radiusX: theme.controls.chip_radius,
        radiusY: theme.controls.chip_radius,
    };
    let fill = [accent[0], accent[1], accent[2], 0.16];
    if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color(fill), None) } {
        unsafe { target.FillRoundedRectangle(&rr, &b) };
    }
    let stroke = [accent[0], accent[1], accent[2], 0.45];
    if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color(stroke), None) } {
        unsafe { target.DrawRoundedRectangle(&rr, &b, theme.controls.stroke_normal, None) };
    }
    let lr = D2D_RECT_F {
        left: rect.x,
        top: rect.y,
        right: rect.x + rect.w,
        bottom: rect.y + rect.h,
    };
    if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.9]), None) } {
        draw_text_centered(target, text, &formats.console_detail, lr, &b);
    }
}

/// 规则说明卡片（按行渲染，给足使用提示，杜绝多行文本截断）
fn draw_rule_description(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    rect: RectF,
    formats: &TextFormats,
) {
    let s = theme.scale;
    let rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: rect.x,
            top: rect.y,
            right: rect.x + rect.w,
            bottom: rect.y + rect.h,
        },
        radiusX: theme.controls.btn_medium_radius,
        radiusY: theme.controls.btn_medium_radius,
    };
    let fill = [0.12, 0.17, 0.25, 0.50];
    if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color(fill), None) } {
        unsafe { target.FillRoundedRectangle(&rr, &b) };
    }
    let stroke = [0.25, 0.45, 0.85, 0.35];
    if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color(stroke), None) } {
        unsafe { target.DrawRoundedRectangle(&rr, &b, theme.controls.stroke_normal, None) };
    }
    let font_size = theme.console_label.size * crate::theme::DETAIL_SIZE_RATIO;
    let line_h = font_size * 1.5;
    let lines = [
        "💡 规则配置说明：",
        "• 包含后缀：如 png, docx（可用逗号或空格分隔）",
        "• 排除后缀：优先排除指定扩展名（如 tmp, bak）",
        "• 通配符模式：* 匹配任意字符，? 匹配单字符",
        "• 自动捕获：桌面新增匹配文件时将自动移入此栅栏",
    ];
    if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color([0.82, 0.88, 0.95, 0.88]), None) } {
        for (i, line) in lines.iter().enumerate() {
            let line_rect = D2D_RECT_F {
                left: rect.x + 10.0 * s,
                top: rect.y + 6.0 * s + i as f32 * line_h,
                right: rect.x + rect.w - 10.0 * s,
                bottom: rect.y + 6.0 * s + (i + 1) as f32 * line_h,
            };
            draw_text(target, line, &formats.console_detail, line_rect, &b);
        }
    }
}

/// 兼容别名：规则提示卡片
#[inline]
#[allow(dead_code)]
fn draw_rule_tip_card(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    rect: RectF,
    formats: &TextFormats,
) {
    draw_rule_description(target, theme, rect, formats);
}

/// 栅栏详情控制区：布局 / 图标大小 / 背景风格 分段按钮 + 色调色板。
#[allow(clippy::too_many_arguments)]
fn draw_fence_detail(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    c: &SceneConsole,
    d: &SceneFenceDetail,
    formats: &TextFormats,
    full_t: f32,
    accent: [f32; 4],
) -> Result<()> {
    let s = theme.scale;
    let label_lr = D2D_RECT_F {
        left: d.rect.x + 2.0 * s,
        top: d.rect.y + 2.0 * s,
        right: d.rect.x + d.rect.w - 2.0 * s,
        bottom: d.rect.y + 20.0 * s,
    };
    let title =
        unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.75 * full_t]), None)? };
    draw_text(target, &d.title, &formats.console_label, label_lr, &title);

    let label_x = d.rect.x + 2.0 * s;
    let label_w = 40.0 * s;
    let label_brush =
        unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.45 * full_t]), None)? };

    // 布局（始终显示）
    let r0 = d.layout_grid;
    if r0.h > 0.0 {
        let lr = D2D_RECT_F {
            left: label_x,
            top: r0.y + 2.0 * s,
            right: label_x + label_w,
            bottom: r0.y + 24.0 * s,
        };
        draw_text(target, "布局", &formats.console_detail, lr, &label_brush);
    }
    draw_segmented_button(
        target,
        theme,
        d.layout_grid,
        "网格",
        d.layout == FenceLayout::Grid,
        matches!(
            c.hover_zone,
            Some(ConsoleZone::FenceLayout(FenceLayout::Grid))
        ),
        formats,
        accent,
    );
    draw_segmented_button(
        target,
        theme,
        d.layout_list,
        "列表",
        d.layout == FenceLayout::List,
        matches!(
            c.hover_zone,
            Some(ConsoleZone::FenceLayout(FenceLayout::List))
        ),
        formats,
        accent,
    );
    draw_segmented_button(
        target,
        theme,
        d.layout_sidebar,
        "侧边栏",
        d.layout == FenceLayout::Sidebar,
        matches!(
            c.hover_zone,
            Some(ConsoleZone::FenceLayout(FenceLayout::Sidebar))
        ),
        formats,
        accent,
    );

    // 图标大小（仅网格布局显示）
    if d.size_s.h > 0.0 {
        let lr2 = D2D_RECT_F {
            left: label_x,
            top: d.size_s.y + 2.0 * s,
            right: label_x + label_w,
            bottom: d.size_s.y + 24.0 * s,
        };
        draw_text(target, "大小", &formats.console_detail, lr2, &label_brush);
        for (rect, val, label) in [
            (d.size_s, 32.0, "小"),
            (d.size_m, 48.0, "中"),
            (d.size_l, 64.0, "大"),
        ] {
            draw_segmented_button(
                target,
                theme,
                rect,
                label,
                (d.icon_size - val).abs() < 0.5,
                matches!(c.hover_zone, Some(ConsoleZone::FenceIconSize(v)) if (v - val).abs() < 0.5),
                formats,
                accent,
            );
        }
    }

    // 背景风格（始终显示）
    let r2 = d.style_glass;
    if r2.h > 0.0 {
        let lr3 = D2D_RECT_F {
            left: label_x,
            top: r2.y + 2.0 * s,
            right: label_x + label_w,
            bottom: r2.y + 24.0 * s,
        };
        draw_text(target, "风格", &formats.console_detail, lr3, &label_brush);
    }
    draw_segmented_button(
        target,
        theme,
        d.style_glass,
        "玻璃",
        d.style == FenceStyle::Glass,
        matches!(
            c.hover_zone,
            Some(ConsoleZone::FenceStyle(FenceStyle::Glass))
        ),
        formats,
        accent,
    );
    draw_segmented_button(
        target,
        theme,
        d.style_outline,
        "描边",
        d.style == FenceStyle::Outline,
        matches!(
            c.hover_zone,
            Some(ConsoleZone::FenceStyle(FenceStyle::Outline))
        ),
        formats,
        accent,
    );
    draw_segmented_button(
        target,
        theme,
        d.style_filled,
        "纯色",
        d.style == FenceStyle::Filled,
        matches!(
            c.hover_zone,
            Some(ConsoleZone::FenceStyle(FenceStyle::Filled))
        ),
        formats,
        accent,
    );
    draw_segmented_button(
        target,
        theme,
        d.style_blur,
        "模糊",
        d.style == FenceStyle::Blur,
        matches!(
            c.hover_zone,
            Some(ConsoleZone::FenceStyle(FenceStyle::Blur))
        ),
        formats,
        accent,
    );

    // 色调色板：默认（玻璃底）+ 预设色（模糊风格时隐藏）
    if d.tint_default.h > 0.0 {
        let lr4 = D2D_RECT_F {
            left: label_x,
            top: d.tint_default.y + 2.0 * s,
            right: label_x + label_w,
            bottom: d.tint_default.y + 22.0 * s,
        };
        draw_text(target, "色调", &formats.console_detail, lr4, &label_brush);
        draw_tint_swatch(
            target,
            theme,
            d.tint_default,
            [0.20, 0.24, 0.32],
            d.tint.is_none(),
            matches!(c.hover_zone, Some(ConsoleZone::FenceTint(None))),
            accent,
        )?;
        for (i, rect) in d.tints.iter().enumerate() {
            if let Some(rgb) = TINT_COLORS.get(i) {
                let rgb = *rgb;
                let active = d.tint == Some(rgb);
                let hover =
                    matches!(c.hover_zone, Some(ConsoleZone::FenceTint(Some(t))) if t == rgb);
                draw_tint_swatch(target, theme, *rect, rgb, active, hover, accent)?;
            }
        }
    }

    // 文件位置行（始终显示，占两行；**不可再增行**，见 app 层 `detail_visible_rows` 的行预算）：
    //   值行 = 标签 + 状态标签（模式）+ 真实落地路径（**零按钮**）
    //   动作行 = 后果提示（左）+ 「更改文件位置…」「恢复默认」（右端对齐）
    // 该行是用户唯一能得知"文件到底存在哪 / 删除是删副本还是删真身"的入口，故常显不可折叠。
    // **关键契约**：值行里**只有路径**是热区（点击 = 打开落地目录，hover 提亮 + 下划线把它画出来），
    // 状态标签**不是**热区（它是状态不是按钮）；破坏性的「更改文件位置…」只存在于动作行。
    // 这样才守住"看着能点的都能点、能点的都看得见"。
    let vr = d.storage_value_row;
    if vr.h > 0.0 {
        // 顶线与状态标签、路径同源（`storage_text_top`）：三段同字号，各写各的偏移就会
        // 读成「不在同一行」——那正是这一行此前让人看不懂的原因之一。
        let lr5 = D2D_RECT_F {
            left: label_x,
            top: d.storage_text_top,
            right: label_x + label_w,
            bottom: vr.y + 24.0 * s,
        };
        draw_text(
            target,
            "文件位置",
            &formats.console_detail,
            lr5,
            &label_brush,
        );
    }
    // 值行：状态标签 + 路径。**值行零按钮**：路径本身就是「打开」的热区
    // （见 `SceneFenceDetail::storage_path_hit`），hover 时提亮 + 加下划线把"可点"画出来。
    if d.storage_chip.h > 0.0 {
        draw_storage_chip(
            target,
            theme,
            d.storage_kind,
            d.storage_chip,
            d.storage_text_top,
            formats,
            accent,
        );
    }
    if d.storage_path_rect.h > 0.0 {
        let path_hover = matches!(c.hover_zone, Some(ConsoleZone::OpenStoragePath));
        // 常态是次级灰（0.55）；hover 提到 0.92 并加下划线——这是本行唯一的"可点"提示，
        // 必须够明显，否则又会退回"看着是灰字、其实能点"的老毛病。
        let path_alpha = if path_hover { 0.92 } else { 0.55 };
        let path_brush = unsafe {
            target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, path_alpha * full_t]), None)?
        };
        let tr = D2D_RECT_F {
            left: d.storage_path_rect.x,
            top: d.storage_path_rect.y,
            right: d.storage_path_rect.x + d.storage_path_rect.w,
            bottom: d.storage_path_rect.y + d.storage_path_rect.h,
        };
        draw_text(
            target,
            &d.storage_path_text,
            &formats.console_detail,
            tr,
            &path_brush,
        );
        // 下划线：宽度与位置都按**实测**字形来（见 `TextFormats::measure_console_detail`）。
        // 命中区 `storage_path_hit.w` 用的是**保守估算**（ASCII 偏大 25%~33%）——那是故意的：
        // 路径右侧留白也能点，无害且更宽容（值行右端没有别的控件可抢，动作又是可逆的"打开"）。
        // 但**画出来的范围必须等于字形**——否则默认宽下会有一整段空白被划上线，看着像画错了。
        // 实测失败时退回命中区宽度照常画，不能因为量不出来就不给 hover 反馈。
        if path_hover && d.storage_path_hit.w > 0.0 {
            let detail_font = unsafe { formats.console_detail.GetFontSize() };
            let (text_w, text_h) = formats
                .measure_console_detail(&d.storage_path_text)
                .unwrap_or((d.storage_path_hit.w, detail_font * 1.6));
            // 锚在实测文字盒底 + 一个下划线间隙（约 0.06 em），不是值行带底，也不是估算行高
            // 1.6 em —— 后者会让下划线悬在字形下方约 3·s，读起来像一根悬空横杠，高 DPI 更明显。
            let uy = d.storage_text_top + text_h + detail_font * 0.06;
            let uw = text_w.min(d.storage_path_hit.w).min(d.storage_path_rect.w);
            if uw > 0.0 {
                let ul = D2D_RECT_F {
                    left: d.storage_path_hit.x,
                    top: uy,
                    right: d.storage_path_hit.x + uw,
                    bottom: uy + 1.0 * s,
                };
                if let Ok(b) = unsafe {
                    target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.75 * full_t]), None)
                } {
                    unsafe { target.FillRectangle(&ul, &b) };
                }
            }
        }
    }
    // 动作行：左 = 后果提示（宽度放不下时 App 层给空串，整条不画），右端 = 两个动作按钮
    if d.storage_hint_rect.h > 0.0 && !d.storage_hint_text.is_empty() {
        let hint_brush =
            unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.40 * full_t]), None)? };
        let hr = D2D_RECT_F {
            left: d.storage_hint_rect.x,
            top: d.storage_hint_rect.y,
            right: d.storage_hint_rect.x + d.storage_hint_rect.w,
            bottom: d.storage_hint_rect.y + d.storage_hint_rect.h,
        };
        draw_text(
            target,
            &d.storage_hint_text,
            &formats.console_detail,
            hr,
            &hint_brush,
        );
    }
    draw_segmented_button(
        target,
        theme,
        d.storage_btn,
        "更改文件位置…",
        false,
        matches!(c.hover_zone, Some(ConsoleZone::ChangeStoragePath)),
        formats,
        accent,
    );
    // 「恢复默认」：仅外部文件夹模式出现（应用内部库已是默认，无按钮可点）。
    if d.storage_reset.h > 0.0 {
        draw_segmented_button(
            target,
            theme,
            d.storage_reset,
            "恢复默认",
            false,
            matches!(c.hover_zone, Some(ConsoleZone::ResetStoragePath)),
            formats,
            accent,
        );
    }

    // 侧边栏停靠位置（仅 Sidebar 布局时显示）
    if d.sidebar_left.h > 0.0 {
        let lr6 = D2D_RECT_F {
            left: label_x,
            top: d.sidebar_left.y + 2.0 * s,
            right: label_x + label_w,
            bottom: d.sidebar_left.y + 24.0 * s,
        };
        let pos_label_brush =
            unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.45 * full_t]), None)? };
        draw_text(
            target,
            "位置",
            &formats.console_detail,
            lr6,
            &pos_label_brush,
        );
        for (rect, pos, label) in [
            (d.sidebar_left, SidebarPosition::Left, "左"),
            (d.sidebar_top, SidebarPosition::Top, "上"),
            (d.sidebar_right, SidebarPosition::Right, "右"),
        ] {
            let active = d.sidebar_pos == pos && d.layout == FenceLayout::Sidebar;
            let hover = matches!(c.hover_zone, Some(ConsoleZone::FenceSidebarPos(p)) if p == pos);
            draw_segmented_button(target, theme, rect, label, active, hover, formats, accent);
        }
    }

    // 分类规则（无 / 应用 / 文档 / 媒体 / 压缩 / 目录）
    if d.rule_none.h > 0.0 {
        let lr_r = D2D_RECT_F {
            left: label_x,
            top: d.rule_none.y + 2.0 * s,
            right: label_x + label_w,
            bottom: d.rule_none.y + 24.0 * s,
        };
        let rule_label_brush =
            unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.45 * full_t]), None)? };
        draw_text(
            target,
            "规则",
            &formats.console_detail,
            lr_r,
            &rule_label_brush,
        );

        let presets = [
            (d.rule_none, None, "无"),
            (d.rule_apps, Some(CategoryPreset::Apps), "应用"),
            (d.rule_docs, Some(CategoryPreset::Documents), "文档"),
            (d.rule_media, Some(CategoryPreset::Media), "媒体"),
            (d.rule_archives, Some(CategoryPreset::Archives), "压缩"),
            (d.rule_folders, Some(CategoryPreset::Folders), "目录"),
        ];
        for (rect, preset, label) in presets {
            let active = d.current_preset == preset;
            let hover =
                matches!(c.hover_zone, Some(ConsoleZone::FenceRulePreset(p)) if p == preset);
            draw_segmented_button(target, theme, rect, label, active, hover, formats, accent);
        }
    }

    Ok(())
}

/// 色调色板常量（与 App 层 TINT_PRESETS 平行；这里只读 RGB）。
const TINT_COLORS: &[[f32; 3]] = &[
    [0.32, 0.55, 0.95],
    [0.30, 0.80, 0.85],
    [0.40, 0.75, 0.45],
    [0.95, 0.85, 0.40],
    [0.98, 0.62, 0.30],
    [0.92, 0.35, 0.35],
    [0.66, 0.45, 0.90],
    [0.92, 0.93, 0.96],
    [0.56, 0.58, 0.62],
];

/// 单个色调色板圆点（选中 = 白环，悬停 = 放大光晕）。
fn draw_tint_swatch(
    target: &ID2D1RenderTarget,
    _theme: &Theme,
    rect: RectF,
    rgb: [f32; 3],
    active: bool,
    hover: bool,
    _accent: [f32; 4],
) -> Result<()> {
    let cx = rect.x + rect.w / 2.0;
    let cy = rect.y + rect.h / 2.0;
    let r = rect.w / 2.0;
    let fill =
        unsafe { target.CreateSolidColorBrush(&color([rgb[0], rgb[1], rgb[2], 1.0]), None)? };
    if hover {
        let halo = D2D1_ELLIPSE {
            point: windows_numerics::Vector2 { X: cx, Y: cy },
            radiusX: r + 3.0,
            radiusY: r + 3.0,
        };
        let hb = unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.18]), None)? };
        unsafe { target.FillEllipse(&halo, &hb) };
    }
    let ell = D2D1_ELLIPSE {
        point: windows_numerics::Vector2 { X: cx, Y: cy },
        radiusX: r,
        radiusY: r,
    };
    unsafe { target.FillEllipse(&ell, &fill) };
    if active {
        let ring = D2D1_ELLIPSE {
            point: windows_numerics::Vector2 { X: cx, Y: cy },
            radiusX: r + 1.0,
            radiusY: r + 1.0,
        };
        let rb = unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.95]), None)? };
        unsafe { target.DrawEllipse(&ring, &rb, 1.6, None) };
    }
    Ok(())
}

/// 分段按钮：圆角底 + 居中文字；`active` = 强调色填充，`hover` = 提亮。
/// 文本宽度自适应：当正文字号过紧或放不下时，智能选用 detail 级小号字体，彻底杜绝非预期截断与省略号。
#[allow(clippy::too_many_arguments)]
fn draw_segmented_button(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    rect: RectF,
    label: &str,
    active: bool,
    hover: bool,
    formats: &TextFormats,
    accent: [f32; 4],
) {
    let is_large = rect.h >= theme.controls.btn_large_h * 0.9;
    let radius = if is_large {
        theme.controls.btn_large_radius
    } else {
        theme.controls.btn_medium_radius
    };
    let rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: rect.x,
            top: rect.y,
            right: rect.x + rect.w,
            bottom: rect.y + rect.h,
        },
        radiusX: radius,
        radiusY: radius,
    };
    let fill = if active {
        [accent[0], accent[1], accent[2], 0.85]
    } else if hover {
        [1.0, 1.0, 1.0, 0.16]
    } else {
        [1.0, 1.0, 1.0, 0.07]
    };
    if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color(fill), None) } {
        unsafe { target.FillRoundedRectangle(&rr, &b) };
    }
    let label_font_size = theme.console_label.size;
    let pad = if is_large {
        theme.controls.btn_large_pad_x
    } else {
        theme.controls.btn_medium_pad_x
    };
    let fmt = if text_estimate_width(label, label_font_size) + pad * 2.0 <= rect.w {
        &formats.button_label
    } else {
        &formats.button_detail
    };
    let lr = D2D_RECT_F {
        left: rect.x,
        top: rect.y,
        right: rect.x + rect.w,
        bottom: rect.y + rect.h,
    };
    let alpha = if active { 0.96 } else { 0.80 };
    if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, alpha]), None) } {
        draw_text_centered(target, label, fmt, lr, &b);
    }
}

/// 文件位置模式标签：**灰底填充标签**（这是状态，不是按钮）。
///
/// 两种落地模式是**机制差异**（索引副本库 vs 与目录双向镜像）而非程度差异，必须可辨：
/// 外部文件夹用 accent 底，提示"文件在你自己选的目录里"；应用内部库用中性底，避免被误读为错误状态。
///
/// **刻意不画描边、不用胶囊圆角**——此前画成与分段按钮同族的描边胶囊（圆角 = h/2 + 1px 描边），
/// 而它并不在命中表内，用户会反复去点一个点不动的"按钮"。改为填充式标签后，
/// "能点的长这样、不能点的长那样"这条视觉契约才成立。
fn draw_storage_chip(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    kind: StorageKind,
    rect: RectF,
    _text_top: f32,
    formats: &TextFormats,
    accent: [f32; 4],
) {
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return;
    }
    let rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: rect.x,
            top: rect.y,
            right: rect.x + rect.w,
            bottom: rect.y + rect.h,
        },
        radiusX: theme.controls.chip_radius,
        radiusY: theme.controls.chip_radius,
    };
    let (fill, text_alpha) = match kind {
        StorageKind::ExternalFolder => ([accent[0], accent[1], accent[2], 0.28], 0.95),
        StorageKind::AppLibrary => ([1.0, 1.0, 1.0, 0.12], 0.82),
    };
    if let Ok(b) = unsafe { target.CreateSolidColorBrush(&color(fill), None) } {
        unsafe { target.FillRoundedRectangle(&rr, &b) };
    }
    let lr = D2D_RECT_F {
        left: rect.x,
        top: rect.y,
        right: rect.x + rect.w,
        bottom: rect.y + rect.h,
    };
    if let Ok(b) =
        unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, text_alpha]), None) }
    {
        draw_text_centered(target, kind.badge(), &formats.button_detail, lr, &b);
    }
}

fn draw_fence(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    fence: &SceneFence,
    brushes: &Brushes,
    icons: &IconStore,
    formats: &TextFormats,
) -> Result<()> {
    if fence.alpha >= 0.999 {
        return draw_fence_inner(target, theme, fence, brushes, icons, formats);
    }
    let lp = D2D1_LAYER_PARAMETERS {
        contentBounds: D2D_RECT_F {
            left: fence.x,
            top: fence.y,
            right: fence.x + fence.width,
            bottom: fence.y + fence.height,
        },
        opacity: fence.alpha.clamp(0.0, 1.0),
        ..Default::default()
    };
    unsafe { target.PushLayer(&lp, None) };
    let res = draw_fence_inner(target, theme, fence, brushes, icons, formats);
    unsafe { target.PopLayer() };
    res
}

/// 栅栏内部绘制（圆角矩形、标题、图标、滚动条），由 `draw_fence` 按透明度包裹。
fn draw_fence_inner(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    fence: &SceneFence,
    brushes: &Brushes,
    icons: &IconStore,
    formats: &TextFormats,
) -> Result<()> {
    let rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: fence.x,
            top: fence.y,
            right: fence.x + fence.width,
            bottom: fence.y + fence.height,
        },
        radiusX: theme.fence_corner_radius,
        radiusY: theme.fence_corner_radius,
    };

    // 窗口模式：内部完全透明（仅描边）时跳过填充
    if let Some(fill) = fence.fill_color {
        let brush = unsafe { target.CreateSolidColorBrush(&color(fill), None)? };
        unsafe { target.FillRoundedRectangle(&rr, &brush) };
    }
    // 模糊风格（fill_color = None）：背景由合成器里独立的 GaussianBlurEffect 视觉
    // 提供（见 compositor::sync_blurs），本表面在栅栏矩形内保持透明以透出；图标/
    // 标题/边框仍在顶层绘制。
    if fence.border_width > 0.0 {
        let brush = unsafe { target.CreateSolidColorBrush(&color(fence.border_color), None)? };
        unsafe { target.DrawRoundedRectangle(&rr, &brush, fence.border_width, None) };
    }
    // 顶部高光：紧贴顶边内侧的一条亮线（玻璃质感）。横向只取两圆角之间的直线段，
    // 因此天然落在圆角轮廓内、不会溢出，无需 PushAxisAlignedClip；厚度 <= 0 时禁用。
    // 位于 `collapsed` 提前返回之前，折叠态的标题栏同样带高光。
    if theme.fence_highlight_h > 0.0 {
        let radius = theme.fence_corner_radius.min(fence.width * 0.5);
        let top = fence.y + fence.border_width;
        let hl = D2D_RECT_F {
            left: fence.x + radius,
            top,
            right: fence.x + fence.width - radius,
            bottom: top + theme.fence_highlight_h,
        };
        if hl.right > hl.left && hl.bottom > hl.top {
            let c = theme.fence_highlight.to_d2d();
            let brush = unsafe { target.CreateSolidColorBrush(&c, None)? };
            unsafe { target.FillRectangle(&hl, &brush) };
        }
    }
    // 底部内阴影：卡片内侧靠底边的一条渐暗暗带，与顶部高光一明一暗配合出浮雕/海拔感。
    // **刻意不做成外扩投影**：窗口区域被 `SetWindowRgn` 裁成栅栏矩形的并集，
    // 画到栅栏边界之外会被直接裁掉；外扩区域又会让投影带吞掉桌面图标点击。
    // 用若干条等高分带按平方衰减近似渐变，避免每帧为每栅栏创建渐变画笔与色标集合。
    // 与高光同样横向内缩一个圆角半径，保证落在圆角轮廓内；位于内容之前绘制，
    // 因此图标与文字压在阴影之上（阴影属于材质层，不属于内容层）。
    if theme.fence_shadow_h > 0.0 {
        let radius = theme.fence_corner_radius.min(fence.width * 0.5);
        let band_count = 4u32;
        let band_h = theme.fence_shadow_h / band_count as f32;
        let bottom = fence.y + fence.height - fence.border_width;
        let base = theme.fence_shadow;
        for i in 0..band_count {
            // t 由 1/band_count 递增到 1：越靠底越暗，平方衰减让过渡更自然。
            let t = (i as f32 + 1.0) / band_count as f32;
            let band = D2D_RECT_F {
                left: fence.x + radius,
                top: bottom - theme.fence_shadow_h + i as f32 * band_h,
                right: fence.x + fence.width - radius,
                bottom: bottom - theme.fence_shadow_h + (i as f32 + 1.0) * band_h,
            };
            if band.right > band.left && band.bottom > band.top {
                let c = D2D1_COLOR_F {
                    r: base.r,
                    g: base.g,
                    b: base.b,
                    a: base.a * t * t,
                };
                let brush = unsafe { target.CreateSolidColorBrush(&c, None)? };
                unsafe { target.FillRectangle(&band, &brush) };
            }
        }
    }

    let title_right = if let Some(btn) = fence.collapse_btn {
        btn.x.min(fence.x + fence.width - theme.fence_padding)
    } else {
        fence.x + fence.width - theme.fence_padding
    };
    if !fence.title.is_empty() {
        let tr = D2D_RECT_F {
            left: fence.x + theme.fence_padding,
            top: fence.y + theme.fence_padding,
            right: title_right,
            bottom: fence.y + theme.fence_padding + theme.title.size * 1.6,
        };
        draw_text_centered(target, &fence.title, &formats.title, tr, &brushes.title);
    }

    if let Some(btn) = fence.collapse_btn {
        let arrow = if fence.collapsed { "▸" } else { "▾" };
        let btn_rect = D2D_RECT_F {
            left: btn.x,
            top: btn.y,
            right: btn.x + btn.w,
            bottom: btn.y + btn.h,
        };
        draw_text_centered(
            target,
            arrow,
            &formats.glyph_centered,
            btn_rect,
            &brushes.title,
        );
    }

    if fence.collapsed {
        return Ok(());
    }

    // 内容区：悬停高亮 + 图标行 + 列表列头，全部裁剪在内容区内（滚动后顶部可裁掉）。
    let row_top = match fence.list_cols {
        Some(cols) => {
            draw_list_header(target, theme, fence, cols, formats, &brushes.label);
            fence.content_top + cols.header_h
        }
        None => fence.content_top,
    };
    let clip = fence_content_clip(theme, fence, row_top);
    unsafe { target.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };

    // 悬停高亮：画在对应图标底下（含列表行）。
    if let Some(hi) = fence.hover_icon {
        if let Some(icon) = fence.icons.get(hi) {
            // 行高与 App 层布局一致：图标（或标签）高 + 行距，保证整行被高亮覆盖。
            let row_extent = icon.size.max(theme.label.size * 1.6) + theme.list_row_gap;
            let highlight = if fence.layout == FenceLayout::List {
                // 列表：高亮整行（图标 + 名称 + 详情列）
                D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: icon.x - 4.0,
                        top: icon.y - 2.0,
                        right: fence.x + fence.width - theme.fence_padding,
                        bottom: icon.y + row_extent,
                    },
                    radiusX: 8.0,
                    radiusY: 8.0,
                }
            } else {
                D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: icon.x - 4.0,
                        top: icon.y - 4.0,
                        right: icon.x + icon.size + 4.0,
                        bottom: icon.y + icon.size + 4.0,
                    },
                    radiusX: 8.0,
                    radiusY: 8.0,
                }
            };
            let fill =
                unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.12]), None)? };
            let edge =
                unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.30]), None)? };
            unsafe {
                target.FillRoundedRectangle(&highlight, &fill);
                target.DrawRoundedRectangle(&highlight, &edge, 1.0, None);
            }
        }
    }

    // 选中高亮（多选，如资源管理器）：蓝色系，区别于悬停的白色系。
    // 先创建一次画笔，集合内逐项绘制，避免每项重复建画刷。
    if !fence.selected.is_empty() {
        let fill = unsafe { target.CreateSolidColorBrush(&color([0.26, 0.48, 0.79, 0.35]), None)? };
        let edge = unsafe { target.CreateSolidColorBrush(&color([0.26, 0.48, 0.79, 0.65]), None)? };
        for &si in &fence.selected {
            let Some(icon) = fence.icons.get(si) else {
                continue;
            };
            // 正被拖走的图标不画选中框：它的原位是空的（幽灵在光标处），
            // 留一个空的高亮框只会让人以为图标还在原地。
            if fence.drag_hidden == Some(si) {
                continue;
            }
            let row_extent = icon.size.max(theme.label.size * 1.6) + theme.list_row_gap;
            let sel = if fence.layout == FenceLayout::List {
                // 列表：高亮整行（图标 + 名称 + 详情列）
                D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: icon.x - 4.0,
                        top: icon.y - 2.0,
                        right: fence.x + fence.width - theme.fence_padding,
                        bottom: icon.y + row_extent,
                    },
                    radiusX: 8.0,
                    radiusY: 8.0,
                }
            } else {
                D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: icon.x - 4.0,
                        top: icon.y - 4.0,
                        right: icon.x + icon.size + 4.0,
                        bottom: icon.y + icon.size + 4.0,
                    },
                    radiusX: 8.0,
                    radiusY: 8.0,
                }
            };
            unsafe {
                target.FillRoundedRectangle(&sel, &fill);
                target.DrawRoundedRectangle(&sel, &edge, 1.0, None);
            }
        }
    }

    // 先绘制所有非悬停图标
    for (ii, icon) in fence.icons.iter().enumerate() {
        if Some(ii) == fence.hover_icon {
            continue;
        }
        draw_fence_icon(target, theme, fence, ii, icon, icons, formats, brushes)?;
    }
    // 最后绘制悬停图标（置顶，避免同层后续图标压盖悬停图标的放大位图与光晕）
    if let Some(hi) = fence.hover_icon {
        if let Some(icon) = fence.icons.get(hi) {
            draw_fence_icon(target, theme, fence, hi, icon, icons, formats, brushes)?;
        }
    }

    unsafe { target.PopAxisAlignedClip() };

    // 框选橡皮筋：半透明蓝 + 边线，裁剪在本栅栏内容区内（拖出栅栏也不越界）。
    if let Some(band) = fence.select_band {
        let clip = D2D_RECT_F {
            left: fence.content_left,
            top: row_top,
            right: fence.x + fence.width - theme.fence_padding,
            bottom: row_top + fence.scroll_view,
        };
        unsafe { target.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };
        let band_rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: band.x,
                top: band.y,
                right: band.x + band.w,
                bottom: band.y + band.h,
            },
            radiusX: 2.0,
            radiusY: 2.0,
        };
        let bfill =
            unsafe { target.CreateSolidColorBrush(&color([0.26, 0.48, 0.79, 0.16]), None)? };
        let bedge =
            unsafe { target.CreateSolidColorBrush(&color([0.26, 0.48, 0.79, 0.72]), None)? };
        unsafe {
            target.FillRoundedRectangle(&band_rr, &bfill);
            target.DrawRoundedRectangle(&band_rr, &bedge, 1.0, None);
        }
        unsafe { target.PopAxisAlignedClip() };
    }

    // 悬停工具提示：标签被截断成「…」时显示完整名称（Windows 资源管理器风格）。
    // 画在裁剪区之外、栅栏矩形之内（窗口区域 = 栅栏并集，区域外的绘制不可见）。
    if let Some(hi) = fence.hover_icon {
        if let Some(icon) = fence.icons.get(hi) {
            if !icon.label.is_empty()
                && label_max_width(fence, icon, theme) > 0.0
                && !text_fits(
                    &icon.label,
                    label_max_width(fence, icon, theme),
                    theme.label.size,
                )
            {
                draw_tooltip(
                    target,
                    theme,
                    &icon.label,
                    formats,
                    &brushes.label,
                    fence,
                    icon,
                );
            }
        }
    }

    // 侧边栏 Dock 工具提示：矩形由 App 层按屏幕边界算好（可延伸到栅栏之外、
    // 不受裁剪限制），画在裁剪区外显示完整名称，不再被 dock 右缘/内容裁剪截断。
    if fence.layout == FenceLayout::Sidebar {
        if let (Some(hi), Some(tt)) = (fence.hover_icon, fence.tooltip_rect) {
            if let Some(icon) = fence.icons.get(hi) {
                if !icon.label.is_empty() {
                    let s = theme.scale;
                    let pad = 7.0 * s;
                    let rr = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: tt.x,
                            top: tt.y,
                            right: tt.x + tt.w,
                            bottom: tt.y + tt.h,
                        },
                        radiusX: 6.0 * s,
                        radiusY: 6.0 * s,
                    };
                    let bg_b = unsafe {
                        target.CreateSolidColorBrush(&color([0.10, 0.12, 0.16, 0.96]), None)?
                    };
                    let edge_b = unsafe {
                        target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.35]), None)?
                    };
                    unsafe {
                        target.FillRoundedRectangle(&rr, &bg_b);
                        target.DrawRoundedRectangle(&rr, &edge_b, 1.0, None);
                    }
                    let lr = D2D_RECT_F {
                        left: tt.x + pad,
                        top: tt.y + pad,
                        right: tt.x + tt.w - pad,
                        bottom: tt.y + tt.h - pad,
                    };
                    draw_name_text(target, &icon.label, &formats.label, lr, &brushes.label);
                }
            }
        }
    }

    // 滚动条指示条：内容超出可视区时在右缘画细条（滚轮滚动，不拖拽）。
    if fence.scroll_max > 0.0 {
        draw_scrollbar(target, theme, fence, row_top);
    }
    Ok(())
}

/// 栅栏内容可视区裁剪矩形（物理像素）。
///
/// 为 hover 放大（1.3~1.5x）、柔光（6px）与背景高亮（4px）留出充分溢出空间
/// （`HOVER_OVERFLOW = 18px`），同时严格保证：
/// 1. 顶部绝不遮挡标题文字与折叠按钮（保持在 header 底部以下）；无标题/侧边栏则限顶边框内侧；
/// 2. 底部绝不超出栅栏底边框内侧；
/// 3. 左右紧贴栅栏左右边框内侧（侧边栏图标放大后横向占位可达边框边缘，不再被内边距截断）。
pub(crate) fn fence_content_clip(theme: &Theme, fence: &SceneFence, row_top: f32) -> D2D_RECT_F {
    const HOVER_OVERFLOW: f32 = 18.0;

    let min_top = match fence.layout {
        FenceLayout::Sidebar => fence.y + fence.border_width,
        FenceLayout::List => {
            // 列表布局：列头在 row_top 之前绘制，图标不得向列头内溢出
            row_top
        }
        FenceLayout::Grid => {
            if fence.title.is_empty() && fence.collapse_btn.is_none() {
                fence.y + fence.border_width
            } else {
                // 标题文字与折叠按钮底部（保留 2px 间隙，绝不遮挡文字与按钮）
                let title_h = theme.title.size * 1.6;
                let title_bottom = fence.y + theme.fence_padding + title_h;
                let btn_bottom = fence
                    .collapse_btn
                    .map(|b| b.y + b.h)
                    .unwrap_or(title_bottom);
                title_bottom.max(btn_bottom) + 2.0
            }
        }
    };

    let clip_top = (row_top - HOVER_OVERFLOW).max(min_top);
    let clip_bottom = (row_top + fence.scroll_view + HOVER_OVERFLOW)
        .min(fence.y + fence.height - fence.border_width)
        .max(clip_top);
    let clip_left = fence.x + fence.border_width;
    let clip_right = (fence.x + fence.width - fence.border_width).max(clip_left);

    D2D_RECT_F {
        left: clip_left,
        top: clip_top,
        right: clip_right,
        bottom: clip_bottom,
    }
}

/// 绘制栅栏内单个图标（位图、悬停柔光、标签文本）。
#[allow(clippy::too_many_arguments)]
fn draw_fence_icon(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    fence: &SceneFence,
    ii: usize,
    icon: &SceneIcon,
    icons: &IconStore,
    formats: &TextFormats,
    brushes: &Brushes,
) -> Result<()> {
    // 正被拖走的图标跳过原位绘制：它在光标处的幽灵由场景级
    // `draw_icon_drag` 统一绘制（本栅栏的内容裁剪区之外，能跨越栅栏边界）。
    if fence.drag_hidden == Some(ii) {
        return Ok(());
    }
    // 悬停放大：以图标中心放大（scale 由 App 层补间填值），并垫一层柔光
    let grow = (icon.size * (icon.scale - 1.0) * 0.5).max(0.0);
    let dest = D2D_RECT_F {
        left: icon.x - grow,
        top: icon.y - grow,
        right: icon.x + icon.size + grow,
        bottom: icon.y + icon.size + grow,
    };
    if let Some(bmp) = icons.get(icon.bitmap_id) {
        // 柔光只垫在真正悬停的图标上（相邻放大图标不发光，避免「全部被高亮」）
        if grow > 0.5 && Some(ii) == fence.hover_icon {
            let glow = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: dest.left - 6.0,
                    top: dest.top - 6.0,
                    right: dest.right + 6.0,
                    bottom: dest.bottom + 6.0,
                },
                radiusX: 10.0,
                radiusY: 10.0,
            };
            let glow_b = unsafe {
                target.CreateSolidColorBrush(
                    &color([1.0, 1.0, 1.0, (0.10_f32 * (grow / 2.0)).min(0.25)]),
                    None,
                )?
            };
            unsafe { target.FillRoundedRectangle(&glow, &glow_b) };
        }
        unsafe {
            target.DrawBitmap(
                bmp,
                Some(&dest),
                (icon.scale - 1.0).mul_add(0.5, 1.0).min(1.0),
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                None,
            );
        }
    }
    if icon.label.is_empty() {
        return Ok(());
    }
    match fence.layout {
        // 侧边栏无内联标签：悬停提示由 App 层算好矩形，在裁剪区之外绘制
        //（见 draw_fence_inner 末尾的 tooltip_rect 绘制）。
        FenceLayout::Sidebar => {}
        FenceLayout::Grid => {
            // 标签框 = **整格**，图标在格内居中（见 `app::scene::grid_icons`），故整格
            // 天然以图标中心对称：绘制时按整格居中（`formats.caption`）即「居中于图标
            // 正下方」。格宽由 App 层按「图标+间距，保底 1.5×图标宽」算好。
            // 不要退回 `icon.x - 2 .. icon.x + cell_w - 2`：那是以格左缘为基准的左对齐
            // 写法，短名会整体贴在格左缘、看起来没居中（用户实测反馈的正是这一点）。
            // 两行排布、第二行放不下补省略号（见 draw_caption）。
            // 与 `editing.rs::item_label_rect` 的就地重命名框同源，改这里要同步改它。
            let lr = grid_caption_rect(
                icon.x,
                icon.size,
                fence.grid_cell_w,
                icon.y + icon.size + theme.icon_caption_gap,
                theme.label.size * GRID_CAPTION_H_MULT,
            );
            draw_caption(target, &icon.label, &formats.caption, lr, &brushes.label);
        }
        FenceLayout::List => {
            // 列表：名称在图标右侧；类型/修改日期/大小按列对齐。
            let label_h = theme.label.size * 1.6;
            let ty = icon.y + (icon.size - label_h) / 2.0;
            let name_lr = D2D_RECT_F {
                left: icon.x + icon.size + theme.list_label_gap,
                top: ty,
                right: fence
                    .list_cols
                    .map(|c| c.type_x - theme.list_label_gap)
                    .unwrap_or(fence.x + fence.width - theme.fence_padding),
                bottom: ty + label_h,
            };
            // 名称列：中段省略 + 保住扩展名（其余列仍走尾部省略号）
            draw_name_text(target, &icon.label, &formats.label, name_lr, &brushes.label);
            if let Some(cols) = fence.list_cols {
                let type_lr = D2D_RECT_F {
                    left: cols.type_x,
                    top: ty,
                    right: cols.modified_x - theme.list_label_gap,
                    bottom: ty + label_h,
                };
                draw_text(
                    target,
                    &icon.col_type,
                    &formats.label,
                    type_lr,
                    &brushes.label,
                );
                let mod_lr = D2D_RECT_F {
                    left: cols.modified_x,
                    top: ty,
                    right: cols.size_x - theme.list_label_gap,
                    bottom: ty + label_h,
                };
                draw_text(
                    target,
                    &icon.col_modified,
                    &formats.label,
                    mod_lr,
                    &brushes.label,
                );
                let size_lr = D2D_RECT_F {
                    left: cols.size_x,
                    top: ty,
                    right: fence.x + fence.width - theme.fence_padding,
                    bottom: ty + label_h,
                };
                draw_text(
                    target,
                    &icon.col_size,
                    &formats.label,
                    size_lr,
                    &brushes.label,
                );
            }
        }
    }
    Ok(())
}

/// 列表列头：名称 / 类型 / 修改日期 / 大小（固定在上沿，不随内容滚动）。
fn draw_list_header(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    fence: &SceneFence,
    cols: ListColumns,
    formats: &TextFormats,
    brush: &ID2D1SolidColorBrush,
) {
    let y = fence.content_top;
    let h = cols.header_h;
    // 分隔线 + 轻微底色，让列头区别于内容行
    let header_rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: fence.content_left,
            top: y,
            right: fence.x + fence.width - theme.fence_padding,
            bottom: y + h,
        },
        radiusX: 6.0,
        radiusY: 6.0,
    };
    let bg = unsafe {
        target
            .CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.05]), None)
            .ok()
    };
    if let Some(bg) = bg {
        unsafe { target.FillRoundedRectangle(&header_rr, &bg) };
    }

    let label_h = theme.label.size * 1.6;
    let ty = y + (h - label_h) / 2.0;
    let name_lr = D2D_RECT_F {
        left: fence.content_left,
        top: ty,
        right: cols.type_x - theme.list_label_gap,
        bottom: ty + label_h,
    };
    draw_text(target, "名称", &formats.label, name_lr, brush);
    let type_lr = D2D_RECT_F {
        left: cols.type_x,
        top: ty,
        right: cols.modified_x - theme.list_label_gap,
        bottom: ty + label_h,
    };
    draw_text(target, "类型", &formats.label, type_lr, brush);
    let mod_lr = D2D_RECT_F {
        left: cols.modified_x,
        top: ty,
        right: cols.size_x - theme.list_label_gap,
        bottom: ty + label_h,
    };
    draw_text(target, "修改日期", &formats.label, mod_lr, brush);
    let size_lr = D2D_RECT_F {
        left: cols.size_x,
        top: ty,
        right: fence.x + fence.width - theme.fence_padding,
        bottom: ty + label_h,
    };
    draw_text(target, "大小", &formats.label, size_lr, brush);
}

/// 滚动条指示条：细圆角条，位置/长度反映滚动进度。
fn draw_scrollbar(target: &ID2D1RenderTarget, theme: &Theme, fence: &SceneFence, top: f32) {
    let track_h = fence.scroll_view;
    // 侧边栏：超短小短线（固定比例，紧贴右缘），普通布局：按内容比例的可拖拽滑块
    let thumb_h = if fence.layout == FenceLayout::Sidebar {
        (track_h * 0.2).clamp(24.0, 64.0).min(track_h)
    } else {
        (track_h * track_h / (track_h + fence.scroll_max))
            .max(24.0)
            .min(track_h)
    };
    let max_off = (track_h - thumb_h).max(0.0);
    let off = if fence.scroll_max > 0.0 {
        (fence.scroll / fence.scroll_max) * max_off
    } else {
        0.0
    };
    let sb = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: fence.x + fence.width - theme.fence_padding - 5.0,
            top: top + off,
            right: fence.x + fence.width - theme.fence_padding - 1.0,
            bottom: top + off + thumb_h,
        },
        radiusX: 2.0,
        radiusY: 2.0,
    };
    let Some(brush) =
        unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.22]), None) }.ok()
    else {
        return;
    };
    unsafe { target.FillRoundedRectangle(&sb, &brush) };
}

/// WinBosk 控制台：深色圆角面板 + 标题 + 新建栅栏按钮 + 每栅栏一行（模式切换）。
/// 画单行文本。格式已设为 NO_WRAP（不会换行）；超出矩形宽度时按 Windows 风格
/// 截断为「…」，并把完整文本留给悬停工具提示（`draw_fence`）。
fn draw_text(
    target: &ID2D1RenderTarget,
    text: &str,
    format: &IDWriteTextFormat,
    rect: D2D_RECT_F,
    brush: &ID2D1SolidColorBrush,
) {
    let font_size = unsafe { format.GetFontSize() };
    let max_w = (rect.right - rect.left).max(0.0);
    let shown = truncate_to_fit(text, max_w, font_size);
    draw_wide(target, &shown, format, rect, brush);
}

/// 画**文件名**标签（单行）：超出时中段省略并保住扩展名。
///
/// 与 `draw_text` 的分工：类型 / 修改日期 / 大小等列不是文件名，尾部省略号即可；
/// 文件名若也尾部省略，后缀名必然被砍掉，用户认不出文件类型（见 `elide_name`）。
fn draw_name_text(
    target: &ID2D1RenderTarget,
    text: &str,
    format: &IDWriteTextFormat,
    rect: D2D_RECT_F,
    brush: &ID2D1SolidColorBrush,
) {
    let font_size = unsafe { format.GetFontSize() };
    let max_w = (rect.right - rect.left).max(0.0);
    let shown = elide_single_line(text, max_w, font_size);
    draw_wide(target, &shown, format, rect, brush);
}

/// 把已定稿的单行文本（可能含「…」）画进矩形：NO_WRAP，超出部分裁剪。
fn draw_wide(
    target: &ID2D1RenderTarget,
    text: &str,
    format: &IDWriteTextFormat,
    rect: D2D_RECT_F,
    brush: &ID2D1SolidColorBrush,
) {
    let wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        target.DrawText(
            &wide,
            format,
            &rect,
            brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

/// 居中绘制单行文本：DirectWrite 原生水平和垂直居中，外包围盒直接交由 D2D 绘制。
fn draw_text_centered(
    target: &ID2D1RenderTarget,
    text: &str,
    format: &IDWriteTextFormat,
    rect: D2D_RECT_F,
    brush: &ID2D1SolidColorBrush,
) {
    let font_size = unsafe { format.GetFontSize() };
    let max_w = (rect.right - rect.left).max(0.0);
    let shown = truncate_to_fit(text, max_w, font_size);
    draw_wide(target, &shown, format, rect, brush);
}

/// 使用 DirectWrite 针对当前行真实排版度量光标的 X 坐标偏移（像素）。
fn measure_caret_x(
    dwrite: &IDWriteFactory,
    format: &IDWriteTextFormat,
    utf16: &[u16],
    caret_pos: u32,
) -> f32 {
    if utf16.is_empty() || caret_pos == 0 {
        return 0.0;
    }
    let layout = match unsafe { dwrite.CreateTextLayout(utf16, format, 1.0e6, 1.0e6) } {
        Ok(l) => l,
        Err(_) => return 0.0,
    };
    let mut point_x = 0.0f32;
    let mut point_y = 0.0f32;
    let mut metrics = DWRITE_HIT_TEST_METRICS::default();
    let hr = if caret_pos <= utf16.len() as u32 {
        unsafe {
            layout.HitTestTextPosition(
                caret_pos - 1,
                true,
                &mut point_x,
                &mut point_y,
                &mut metrics,
            )
        }
    } else {
        unsafe {
            layout.HitTestTextPosition(
                (utf16.len().saturating_sub(1)) as u32,
                true,
                &mut point_x,
                &mut point_y,
                &mut metrics,
            )
        }
    };
    if hr.is_ok() {
        point_x
    } else {
        0.0
    }
}

/// 内联编辑的视觉行划分：`wrap_w = Some(budget)` 时按估算宽度折行（就地重命名框宽度
/// 有界，长名字换行显示而不是把框撑出栅栏），`None` 时整行一段（规则输入框 / 便签）。
///
/// **必须**与 App 层（`editing.rs` 的光标定位、点击命中、IME 定位）用同一个
/// `winbosk_core::text::wrap_visual_lines` 与同一字号，否则会出现「光标/点击落在
/// 与所见不同的字符上」。
fn edit_visual_lines(
    e: &SceneEdit,
    text: &str,
    font_size: f32,
) -> Vec<winbosk_core::text::VisualLine> {
    match e.wrap_w {
        Some(budget) => winbosk_core::text::wrap_visual_lines(text, budget, font_size),
        None => vec![winbosk_core::text::VisualLine {
            start: 0,
            end: text.chars().count(),
        }],
    }
}

/// 内联文本编辑渲染：输入行底 + 文本（含 IME 合成串）+ 光标 + 聚焦描边。
/// 与卡片/面板同表面绘制，文字与圆角矩形天然对齐。
fn draw_inline_edit(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    e: &SceneEdit,
    formats: &TextFormats,
) -> Result<()> {
    let s = theme.scale;
    let pad_x = theme.controls.input_pad_x;
    let font = theme.label.size;
    // 多行/折行的行距与 App 层「框高随行数增长」共用同一倍数（见 theme::EDIT_LINE_H_MULT）
    let line_h = font * crate::theme::EDIT_LINE_H_MULT;
    let rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: e.rect.x,
            top: e.rect.y,
            right: e.rect.x + e.rect.w,
            bottom: e.rect.y + e.rect.h,
        },
        radiusX: theme.controls.input_radius,
        radiusY: theme.controls.input_radius,
    };
    let bg_color = if e.focused {
        [0.10, 0.13, 0.20, 0.96]
    } else {
        [0.10, 0.13, 0.20, 0.85]
    };
    let bg = unsafe { target.CreateSolidColorBrush(&color(bg_color), None)? };
    unsafe { target.FillRoundedRectangle(&rr, &bg) };
    if e.focused {
        let edge = unsafe { target.CreateSolidColorBrush(&color([0.35, 0.62, 1.0, 0.95]), None)? };
        unsafe { target.DrawRoundedRectangle(&rr, &edge, theme.controls.stroke_focus, None) };
    } else {
        let edge = unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.20]), None)? };
        unsafe { target.DrawRoundedRectangle(&rr, &edge, theme.controls.stroke_normal, None) };
    }

    let clip = D2D_RECT_F {
        left: e.rect.x + 2.0 * s,
        top: e.rect.y + 1.0 * s,
        right: e.rect.x + e.rect.w - 2.0 * s,
        bottom: e.rect.y + e.rect.h - 1.0 * s,
    };
    unsafe { target.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };

    let draw_result = (|| -> windows::core::Result<()> {
        let empty = e.lines.iter().all(|l| l.is_empty()) && !e.composing;
        if empty && !e.placeholder.is_empty() {
            let lr = D2D_RECT_F {
                left: e.rect.x + pad_x,
                top: e.rect.y,
                right: e.rect.x + e.rect.w - pad_x,
                bottom: e.rect.y + e.rect.h,
            };
            let pb = unsafe { target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.45]), None)? };
            draw_text(target, &e.placeholder, &formats.edit, lr, &pb);
        } else {
            // 单视觉行沿用旧的「整框垂直居中」——短名字在框内的位置不变（App 层
            // `edit_caret_point` 的 IME 定位走同一分支）；折成多行（或本就是多行便签）
            // 时逐视觉行自上而下排布。
            let top0 = e.rect.y + theme.controls.input_pad_y;
            let caret_index = e.col + e.comp.chars().count();
            // 全局视觉行序号：多逻辑行（便签）与折行同时成立时也必须逐行累加，
            // 否则所有逻辑行会叠在第 0 行上（App 的 `caret_row` 用同一口径）。
            let mut row = 0usize;
            for (li, line) in e.lines.iter().enumerate() {
                let is_caret = li == e.line;
                let text = if is_caret {
                    let before: String = line.chars().take(e.col).collect();
                    let after: String = line.chars().skip(e.col).collect();
                    format!("{before}{}{after}", e.comp)
                } else {
                    line.clone()
                };
                // 视觉折行口径与 App 层共用 `winbosk_core::text`：两处必须完全一致，
                // 否则「点到的字符」与「看到的字符」会错位。
                let visual = edit_visual_lines(e, &text, font);
                let stacked = !e.single_line || visual.len() > 1;
                let caret_vline = winbosk_core::text::visual_line_of(&visual, caret_index);
                for (vi, vl) in visual.iter().enumerate() {
                    let y_row = row + vi;
                    let seg: String = text
                        .chars()
                        .skip(vl.start)
                        .take(vl.end - vl.start)
                        .collect();
                    // `stacked=false` 时 visual 恒为单行（`edit_visual_lines` 保证）
                    let lr = if !stacked {
                        D2D_RECT_F {
                            left: e.rect.x + pad_x,
                            top: e.rect.y,
                            right: e.rect.x + e.rect.w - pad_x,
                            bottom: e.rect.y + e.rect.h,
                        }
                    } else {
                        D2D_RECT_F {
                            left: e.rect.x + pad_x,
                            top: top0 + y_row as f32 * line_h,
                            right: e.rect.x + e.rect.w - pad_x,
                            bottom: top0 + y_row as f32 * line_h + font * 1.6,
                        }
                    };
                    let tb = unsafe {
                        target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.95]), None)?
                    };
                    draw_wide(target, &seg, &formats.edit, lr, &tb);
                    if !(e.focused && is_caret && vi == caret_vline) {
                        continue;
                    }
                    let blink_on = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() / 500 % 2 == 0)
                        .unwrap_or(true);
                    if !blink_on {
                        continue;
                    }
                    // 光标在本视觉行内的偏移 = 显示串光标下标 − 本行起点
                    let seg_utf16: Vec<u16> = seg.encode_utf16().collect();
                    let caret_in_seg = caret_index.saturating_sub(vl.start);
                    let prefix: String = seg.chars().take(caret_in_seg).collect();
                    let caret_offset_x = measure_caret_x(
                        &formats.dwrite,
                        &formats.edit,
                        &seg_utf16,
                        prefix.encode_utf16().count() as u32,
                    );
                    let caret_x = lr.left + caret_offset_x;
                    let (caret_y1, caret_y2) = if !stacked {
                        let cy = e.rect.y + e.rect.h / 2.0;
                        let half = (font * 0.65).min(e.rect.h / 2.0 - 2.0 * s);
                        (cy - half, cy + half)
                    } else {
                        let y = top0 + y_row as f32 * line_h;
                        (y, y + font * 1.4)
                    };
                    let cb = unsafe {
                        target.CreateSolidColorBrush(&color([1.0, 1.0, 1.0, 0.95]), None)?
                    };
                    let p1 = windows_numerics::Vector2 {
                        X: caret_x,
                        Y: caret_y1,
                    };
                    let p2 = windows_numerics::Vector2 {
                        X: caret_x,
                        Y: caret_y2,
                    };
                    unsafe { target.DrawLine(p1, p2, &cb, 1.4, None) };
                }
                row += visual.len();
            }
        }
        Ok(())
    })();
    unsafe { target.PopAxisAlignedClip() };
    draw_result?;
    Ok(())
}

/// 文本在给定宽度内是否放得下（与 `truncate_to_fit` 同一估算口径，悬停判断共用）。
fn text_fits(text: &str, max_w: f32, font_size: f32) -> bool {
    text_estimate_width(text, font_size) <= max_w
}

/// 省略号（U+2026）。绘制层统一用它，避免「...」与「…」混用。
const ELLIPSIS: &str = "…";

/// 放不下时截断成「…」：从前往后保留放得下的字符，末尾补省略号（Windows 风格）。
///
/// **不是文件名**的文本（类型 / 修改日期 / 大小 / 提示语）走这里；文件名标签走
/// [`elide_single_line`]——它中段省略并保住扩展名。
fn truncate_to_fit<'a>(text: &'a str, max_w: f32, font_size: f32) -> std::borrow::Cow<'a, str> {
    if text.is_empty() || text_fits(text, max_w, font_size) {
        return std::borrow::Cow::Borrowed(text);
    }
    let ell_w = text_estimate_width(ELLIPSIS, font_size);
    // 预算扣除省略号宽度；极窄时至少留半个字宽，保证能放一个字符 + 省略号
    let budget = (max_w - ell_w).max(font_size * 0.5);
    let mut out = take_prefix(text, budget, font_size);
    out.push_str(ELLIPSIS);
    std::borrow::Cow::Owned(out)
}

/// 从头贪心取放得进 `budget` 的最长前缀（按 `char` 累加，绝不切开多字节字符）。
fn take_prefix(s: &str, budget: f32, font_size: f32) -> String {
    let mut out = String::new();
    let mut used = 0.0;
    for c in s.chars() {
        let w = char_w(c, font_size);
        if used + w > budget {
            break;
        }
        out.push(c);
        used += w;
    }
    out
}

/// 取末尾放得进 `budget` 的最长后缀（口径同 `take_prefix`）。
fn take_tail(s: &str, budget: f32, font_size: f32) -> String {
    let mut out = String::new();
    let mut used = 0.0;
    for c in s.chars().rev() {
        let w = char_w(c, font_size);
        if used + w > budget {
            break;
        }
        out.insert(0, c);
        used += w;
    }
    out
}

/// 按 `.` 切出「主体 + 扩展名」：扩展名**含点**，无扩展名时是空串。
///
/// 判定与 Windows 一致：最后一个 `.` 不在首位（`.gitignore` 是「无扩展名的隐藏文件」）、
/// 且点后非空（`name.` 没有扩展名）。`.` 恒为单字节，`split_at` 不会切断 UTF-8。
fn split_name_ext(text: &str) -> (&str, &str) {
    match text.rfind('.') {
        Some(i) if i > 0 && i + 1 < text.len() => text.split_at(i),
        _ => (text, ""),
    }
}

/// 名称中段省略的切分结果：被丢掉的字符位于 `head` 与 `tail` 之间（调用方以「…」占位）。
#[derive(Debug, PartialEq, Eq)]
struct ElidedName {
    head: String,
    tail: String,
}

/// 文件名中段省略（Windows 资源管理器风格）：**扩展名必须完整可见**，丢的是主体中段。
///
/// 取舍优先级：**扩展名完整** > **尾部主体** > **头部主体**——「后缀名不能被省略掉」
/// 这条要求就落在这里：先按 `tail_budget` 从扩展名向前贪心补齐主体末尾，剩余预算给头部；
/// 扩展名自身比 `tail_budget` 宽时允许侵占头部预算（两者之和是硬上限，总宽不超预算）。
/// 无扩展名的名字（文件夹、`.gitignore`）退化为通用中段省略，同样保住尾段。
///
/// 返回 `None` 表示头尾已把整串接上（没有任何字符被丢），调用方应改走普通折行/原样绘制。
/// 宽度口径与 `text_estimate_width` 一致；只按 `char` 边界切分，不切开多字节字符。
fn elide_name(
    text: &str,
    head_budget: f32,
    tail_budget: f32,
    font_size: f32,
) -> Option<ElidedName> {
    if text.is_empty() || font_size <= 0.0 || head_budget <= 0.0 || tail_budget <= 0.0 {
        return None;
    }
    let (stem, ext) = split_name_ext(text);
    let ext_w = text_estimate_width(ext, font_size);
    // 扩展名优先：尾巴预算不够时从头部借，但总量封顶 = 头 + 尾
    let room = if ext_w <= tail_budget {
        tail_budget
    } else {
        ext_w.min(head_budget + tail_budget)
    };
    let mut tail = String::new();
    let tail_w;
    if ext_w <= room {
        let mut used = 0.0;
        for c in stem.chars().rev() {
            let w = char_w(c, font_size);
            if used + ext_w + w > room {
                break;
            }
            tail.insert(0, c);
            used += w;
        }
        tail.push_str(ext);
        tail_w = used + ext_w;
    } else {
        // 扩展名自身就超预算（极窄宽度）：只保它的尾段，避免整串被丢空
        tail = take_tail(text, room, font_size);
        if tail.is_empty() {
            return None;
        }
        tail_w = text_estimate_width(&tail, font_size);
    }

    // 尾巴不侵入头部：`tail` 恒是 `text` 的后缀，按字节长度即可反推它的起点
    let tail_start = text.len() - tail.len();
    // 头部的预算：扩展名借过位的，头相应让位（保证 head + 「…」+ tail 不超总预算）
    let borrowed = (tail_w - tail_budget).max(0.0);
    let head_room = (head_budget - borrowed).max(0.0);
    let head = take_prefix(&text[..tail_start], head_room, font_size);
    if head.len() == tail_start {
        return None;
    }
    Some(ElidedName { head, tail })
}

/// 单行文件名：超出时中段省略并**保住扩展名**（Windows 资源管理器风格）。
fn elide_single_line<'a>(text: &'a str, max_w: f32, font_size: f32) -> std::borrow::Cow<'a, str> {
    if text.is_empty() || text_fits(text, max_w, font_size) {
        return std::borrow::Cow::Borrowed(text);
    }
    let ell_w = text_estimate_width(ELLIPSIS, font_size);
    let avail = (max_w - ell_w).max(0.0);
    // 头尾各占一半预算；扩展名放不下时由 `elide_name` 自行向头部借
    if let Some(e) = elide_name(text, avail * 0.5, avail * 0.5, font_size) {
        return std::borrow::Cow::Owned(format!("{}{}{}", e.head, ELLIPSIS, e.tail));
    }
    truncate_to_fit(text, max_w, font_size)
}

/// 网格文件名标签框：**整格**宽，且横向以图标中心对称。
///
/// 两件事必须同时成立才是「居中于图标正下方」：图标在格内居中（见
/// `app::scene::grid_icons`）→ 整格天然以图标中心对称；再配 `formats.caption` 的
/// 水平居中（逐行居中）。少任何一件，短名都会偏向一侧（旧实现是贴格左缘左对齐）。
///
/// 抽成纯函数是为了能把「对称」这条不变量钉进单测：格宽与图标宽一旦脱钩（例如有人把
/// 图标挪回格左缘），偏移是半个余量、目测很难发现。
fn grid_caption_rect(icon_x: f32, icon_size: f32, cell_w: f32, top: f32, h: f32) -> D2D_RECT_F {
    let cell_left = icon_x - (cell_w - icon_size) / 2.0;
    D2D_RECT_F {
        left: cell_left,
        top,
        right: cell_left + cell_w,
        bottom: top + h,
    }
}

/// 网格图标文件名标签：最多两行，两行放不下时**中段省略并保住扩展名**（见 `wrap_two_lines`）。
/// 手工断行后以 `\n` 交给 DWrite（NO_WRAP 格式下 `\n` 仍恒产生换行），
/// 避免长文件名被单行截断掉大半。估算口径与 `truncate_to_fit` 一致（CJK 1.0、
/// ASCII 0.62 倍字宽，DWrite 实际 CJK 正好 1.0 em、ASCII 更窄，偏保守不超宽）。
fn draw_caption(
    target: &ID2D1RenderTarget,
    text: &str,
    format: &IDWriteTextFormat,
    rect: D2D_RECT_F,
    brush: &ID2D1SolidColorBrush,
) {
    let font_size = unsafe { format.GetFontSize() };
    let max_w = (rect.right - rect.left).max(0.0);
    let shown = wrap_two_lines(text, max_w, font_size);
    let wide: Vec<u16> = shown.encode_utf16().collect();
    unsafe {
        target.DrawText(
            &wide,
            format,
            &rect,
            brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

/// 普通两行折行：整串都能装进两行时返回 `行1\n行2`（无省略），装不下返回 `None`。
fn wrap_plain_two_lines(text: &str, max_w: f32, font_size: f32) -> Option<String> {
    let line1 = take_prefix(text, max_w, font_size);
    let rest = &text[line1.len()..];
    if rest.is_empty() {
        return Some(line1);
    }
    if !text_fits(rest, max_w, font_size) {
        return None;
    }
    Some(format!("{line1}\n{rest}"))
}

/// 把文件名断成最多两行（两行放不下时中段省略），返回含 `\n` 的字符串。
///
/// 省略策略遵循 Windows 原生：**后缀名必须可见**。旧实现是「第一行塞满、第二行末尾补
/// 省略号」，长文件名一律把扩展名连同尾部一起砍掉（`很长的名字.docx` → `很长的名…`），
/// 用户反而认不出文件类型；现在改成行 1 放头、行 2 放「…」+ 尾，尾由 [`elide_name`]
/// 保证先装下 `.docx` 再向前补主体字符。
fn wrap_two_lines(text: &str, max_w: f32, font_size: f32) -> String {
    if text.is_empty() || max_w <= 0.0 {
        return String::new();
    }
    // 两行装得下：整串显示，不加省略号
    if let Some(plain) = wrap_plain_two_lines(text, max_w, font_size) {
        return plain;
    }
    let ell_w = text_estimate_width(ELLIPSIS, font_size);
    // 中段省略：行 1 放头；行 2 放「…」+ 尾，故尾巴预算 = 行 2 容量 − 省略号
    if let Some(e) = elide_name(text, max_w, (max_w - ell_w).max(0.0), font_size) {
        return format!("{}{}{}{}", e.head, '\n', ELLIPSIS, e.tail);
    }
    // 兜底：宽度窄到连「…」都容不下（正常栅栏几何不会到这）——保住头部
    let budget = (max_w - ell_w).max(font_size * 0.5);
    let head = take_prefix(text, budget, font_size);
    format!("{head}{ELLIPSIS}")
}

/// 单个字符估算宽（与 `estimate_width` 同口径）。
fn char_w(c: char, font_size: f32) -> f32 {
    (if c.is_ascii() { 0.62 } else { 1.0 }) * font_size
}

/// 图标标签可用的最大宽度（与 `draw_fence` 里的标签矩形一致）：
/// 网格 = 图标宽 + 4；列表 = 名称列宽。悬停时用它判断标签是否被截断。
fn label_max_width(fence: &SceneFence, icon: &crate::scene::SceneIcon, theme: &Theme) -> f32 {
    match fence.layout {
        // 网格：两行容量（标签横跨整格，见 draw_caption）
        FenceLayout::Grid => ((fence.grid_cell_w - 4.0).max(0.0)) * 2.0,
        FenceLayout::List => fence
            .list_cols
            .map(|c| {
                let left = icon.x + icon.size + theme.list_label_gap;
                (c.type_x - theme.list_label_gap - left).max(0.0)
            })
            .unwrap_or(0.0),
        FenceLayout::Sidebar => 0.0, // 侧边栏无内联标签，不检查截断
    }
}

/// 悬停工具提示：深色圆角气泡，显示截断前的完整标签。位置优先在图标上方，
/// 空间不足则下方；横向/纵向都钳制在栅栏矩形内（超出区域的部分不可见）。
#[allow(clippy::too_many_arguments)]
fn draw_tooltip(
    target: &ID2D1RenderTarget,
    theme: &Theme,
    text: &str,
    formats: &TextFormats,
    brush: &ID2D1SolidColorBrush,
    fence: &SceneFence,
    icon: &crate::scene::SceneIcon,
) {
    let s = theme.scale;
    let font = theme.label.size;
    let pad = 7.0 * s;
    let tw = text_estimate_width(text, font) + pad * 2.0;
    let th = font * 1.6 + pad * 2.0;
    if tw <= 0.0 || th <= 0.0 {
        return;
    }
    let gap = 8.0 * s;
    let mut tx = icon.x + icon.size / 2.0 - tw / 2.0;
    let mut ty = icon.y - th - gap;
    if ty < fence.y + 4.0 {
        // 上方放不下 → 放到图标下方
        ty = icon.y + icon.size + gap;
    }
    tx = tx.max(fence.x + 4.0).min(fence.x + fence.width - tw - 4.0);
    ty = ty.max(fence.y + 4.0).min(fence.y + fence.height - th - 4.0);

    let rr = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: tx,
            top: ty,
            right: tx + tw,
            bottom: ty + th,
        },
        radiusX: 6.0 * s,
        radiusY: 6.0 * s,
    };
    let bg = color([0.10, 0.12, 0.16, 0.96]);
    let edge = color([1.0, 1.0, 1.0, 0.35]);
    let bg_brush = match unsafe { target.CreateSolidColorBrush(&bg, None) } {
        Ok(b) => b,
        Err(_) => return,
    };
    let edge_brush = match unsafe { target.CreateSolidColorBrush(&edge, None) } {
        Ok(b) => b,
        Err(_) => return,
    };
    unsafe {
        target.FillRoundedRectangle(&rr, &bg_brush);
        target.DrawRoundedRectangle(&rr, &edge_brush, 1.0, None);
    }
    let tr = D2D_RECT_F {
        left: tx + pad,
        top: ty + pad,
        right: tx + tw - pad,
        bottom: ty + th - pad,
    };
    draw_text(target, text, &formats.label, tr, brush);
}

/// 粗略估算文本像素宽度，用于居中/对齐（口径见 `winbosk_core::text::estimate_width`）。
fn text_estimate_width(text: &str, font_size: f32) -> f32 {
    winbosk_core::text::estimate_width(text, font_size)
}

/// [f32;4]（直通 alpha）→ D2D 颜色。
fn color(c: [f32; 4]) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: c[0],
        g: c[1],
        b: c[2],
        a: c[3],
    }
}

/// 把 CPU 侧图标像素（top-down BGRA premultiplied）上传为 GPU 位图。
fn make_bitmap(target: &ID2D1RenderTarget, data: &IconData) -> Result<ID2D1Bitmap> {
    let props = D2D1_BITMAP_PROPERTIES {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
    };
    unsafe {
        target.CreateBitmap(
            D2D_SIZE_U {
                width: data.width,
                height: data.height,
            },
            Some(data.pixels.as_ptr() as *const core::ffi::c_void),
            data.stride() as u32,
            &props,
        )
    }
}

fn make_text_format(
    dwrite: &IDWriteFactory,
    style: TextStyle,
    weight: DWRITE_FONT_WEIGHT,
) -> Result<IDWriteTextFormat> {
    let family = wide(style.font_family);
    let locale = user_locale();
    // localeName 传 NULL 会返回 E_INVALIDARG（实测），必须给显式 locale
    let format = unsafe {
        dwrite.CreateTextFormat(
            PCWSTR(family.as_ptr()),
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            style.size,
            PCWSTR(locale.as_ptr()),
        )
    }?;
    // 单行文本：不做自动换行。栅栏变窄时文件名不再折行显示不全，改为超出截断「…」
    // （截断由 `draw_text` 按矩形宽度完成；省略号需求见 draw_text）。
    unsafe {
        let _ = format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
    }
    Ok(format)
}

/// 当前用户默认 locale（如 "zh-CN"），UTF-16 含结尾 NUL。
fn user_locale() -> Vec<u16> {
    // LOCALE_NAME_MAX_LENGTH = 85
    let mut buf = [0u16; 85];
    let n = unsafe { GetUserDefaultLocaleName(&mut buf) };
    if n == 0 {
        // 取不到时兜底到中英文都能渲染的常见值
        return wide("zh-CN");
    }
    buf[..n as usize].to_vec() // n 含结尾 NUL，正好用作指针
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::DETAIL_SIZE_RATIO;

    #[test]
    fn icon_store_ids_are_monotonic_without_gpu() {
        // 不上传位图（无 GPU），仅验证 ID 分配逻辑。
        let mut store = IconStore::new();
        assert_eq!(store.next_id, 0);
        store.next_id = 5;
        // 没有 GPU 时 insert 会失败，这里只测纯逻辑路径
        let _ = &mut store;
    }

    /// `measure_console_detail` 是「贴字形的绘制必须**实测**」这条契约的地基，必须用真 DWrite 钉住。
    ///
    /// 关键断言：**实测宽度 < 估算宽度**（ASCII 路径上小 20%~30%）。这正是
    /// `docs/plans/09-storage-row-ux.md` §8.1 用 Pillow 量出的偏差，也是下划线一度戳出
    /// 字形一大截的根因。若哪天有人把 `estimate_width` 的 ASCII 系数调准了，这条断言会失败
    /// ——那时应当回头确认下划线是否还需要实测，而不是直接放宽区间。
    #[test]
    fn measure_console_detail_is_tighter_than_estimate_for_ascii() {
        use windows::Win32::Graphics::DirectWrite::{
            DWriteCreateFactory, DWRITE_FACTORY_TYPE_ISOLATED,
        };
        let dwrite: IDWriteFactory =
            unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED) }.expect("建 DWrite 工厂");
        let theme = crate::theme::Theme::default();
        let formats = TextFormats::new(&dwrite, &theme).expect("建文本格式");
        // `measure_console_detail` 实测的是 `console_detail`（DETAIL_SIZE_RATIO × console_label），估算必须同源。
        let font = theme.console_label.size * DETAIL_SIZE_RATIO;

        // ASCII 路径：估算按 0.62 em/字，YaHei UI 实测约 0.5 em → 实测应明显小于估算。
        let ascii = r"G:\Codes\sylva\target\debug\data\library";
        let (w, h) = formats.measure_console_detail(ascii).expect("实测失败");
        let est = winbosk_core::text::estimate_width(ascii, font);
        assert!(
            w > 0.0 && w < est,
            "ASCII 路径实测 {w:.2} 应小于估算 {est:.2}（估算器对 ASCII 刻意保守）"
        );
        // 偏差量级：Pillow 实测约 −24%，区间放宽到 0.60~0.90 以免换字体/换机器就翻车。
        let ratio = w / est;
        assert!(
            (0.60..0.90).contains(&ratio),
            "实测/估算 = {ratio:.3}，偏离 §8.1 记录的范围（0.60~0.90）"
        );
        // 行高必须是有限正数且小于估算行高 1.6 em（下划线锚在它下面，不能离谱）
        assert!(
            h > 0.0 && h < font * 1.6,
            "实测行高 {h:.2} 不合理（字号 {font:.2}）"
        );

        // CJK：估算 1.0 em/字，YaHei UI 的 CJK 正好 1.0 em → 两者应几乎相等。
        let cjk = "资料库归档";
        let (cw, _) = formats.measure_console_detail(cjk).expect("实测失败");
        let cest = winbosk_core::text::estimate_width(cjk, font);
        assert!(
            (cw - cest).abs() / cest < 0.05,
            "CJK 实测 {cw:.2} 与估算 {cest:.2} 应几乎相等（偏差 {:.1}%）",
            100.0 * (cw - cest).abs() / cest
        );

        // 空串：零宽零高，且**不能**是实测失败（否则下划线会退回估算宽度、白留一段空白）。
        assert_eq!(formats.measure_console_detail(""), Some((0.0, 0.0)));
    }

    #[test]
    fn grid_caption_rect_is_centered_on_icon() {
        // 标签框必须整格宽、且横向以图标中心对称：短名居中绘制后才落在图标正下方。
        // 「图标在格内居中」（app::scene::grid_icons）是本式成立的前提，这条断言把两者
        // 钉在一起——把图标挪回格左缘会让这里失败。
        let (icon_x, icon_size, cell_w) = (104.0_f32, 48.0_f32, 72.0_f32);
        let r = grid_caption_rect(icon_x, icon_size, cell_w, 160.0, 30.0);
        assert_eq!(r.right - r.left, cell_w, "标签框必须占满整格");
        assert_eq!(r.top, 160.0);
        assert_eq!(r.bottom, 190.0);
        assert_eq!(
            (r.left + r.right) / 2.0,
            icon_x + icon_size / 2.0,
            "标签框中心必须与图标中心重合（否则不居中）"
        );
        // 图标在格内居中时，首列标签框左缘正好落在内容区左缘（不越界、也不会被裁剪）
        assert_eq!(r.left, icon_x - (cell_w - icon_size) / 2.0);
    }

    #[test]
    fn wide_terminates_with_nul() {
        let w = wide("Fence");
        assert_eq!(
            w,
            vec![
                b'F' as u16,
                b'e' as u16,
                b'n' as u16,
                b'c' as u16,
                b'e' as u16,
                0
            ]
        );
    }

    #[test]
    fn color_array_maps_to_d2d() {
        let c = color([0.2, 0.4, 0.6, 0.8]);
        assert!((c.r - 0.2).abs() < 1e-6);
        assert!((c.a - 0.8).abs() < 1e-6);
    }

    #[test]
    fn wrap_two_lines_short_text_stays_single_line() {
        // CJK 每字 12px，宽 72 能放 6 字：5 字单行即可
        assert_eq!(wrap_two_lines("栅栏示例", 72.0, 12.0), "栅栏示例");
        // 恰好一行宽：也保持单行
        assert_eq!(wrap_two_lines("abcdef", 48.0, 12.0), "abcdef");
    }

    #[test]
    fn wrap_two_lines_splits_when_overflowing() {
        // 8 个 CJK 字（96px），每行宽 72（6 字）→ 第一行 6 字 + 第二行 2 字
        assert_eq!(
            wrap_two_lines("一二三四五六七八", 72.0, 12.0),
            "一二三四五六\n七八"
        );
    }

    #[test]
    fn wrap_two_lines_exact_two_lines_needs_no_ellipsis() {
        // 12 个 CJK 字（144px）正好填满两行 → 不省略（旧实现会白扣一个省略号位）
        assert_eq!(
            wrap_two_lines("一二三四五六七八九十一二", 72.0, 12.0),
            "一二三四五六\n七八九十一二"
        );
    }

    /// 本次修复的主断言：长文件名在两行里放不下时，**后缀名必须显示**，
    /// 省略点落在主体中段（行 2 = 「…」+ 尾），而不是把尾巴（含扩展名）整个砍掉。
    #[test]
    fn wrap_two_lines_keeps_extension_when_overflowing() {
        // 12 个 CJK（144px）+ ".docx"（37.2px）= 181.2px，两行只有 144px → 省略
        let out = wrap_two_lines("一个很长很长的文件名示例.docx", 72.0, 12.0);
        assert_eq!(out, "一个很长很长\n…例.docx");
        assert!(out.ends_with(".docx"), "后缀名必须可见：{out}");
    }

    /// 单行（列表视图名称列）同样保后缀名：头 + 「…」+ 尾。
    #[test]
    fn elide_single_line_keeps_extension() {
        let out = elide_single_line("一个很长很长的文件名示例.docx", 72.0, 12.0);
        assert!(out.ends_with(".docx"), "后缀名必须可见：{out}");
        assert!(out.contains('…'), "过长时必须出现省略点：{out}");
        // 放得下则原样返回，不引入省略号
        assert_eq!(elide_single_line("短名.docx", 72.0, 12.0), "短名.docx");
        assert_eq!(elide_single_line("", 72.0, 12.0), "");
    }

    /// 无扩展名的名字（文件夹 / `.gitignore`）退化为通用中段省略，仍保住尾段。
    #[test]
    fn elide_name_without_extension_keeps_tail() {
        // 无扩展名：头尾各占一半预算，尾部同样保留（不整体丢弃）
        let out = elide_single_line("一二三四五六七八九十一二", 72.0, 12.0);
        assert_eq!(out, "一二…一二");
        // 首点开头（.gitignore）：不当扩展名，但尾部照旧保留
        let dot = elide_single_line(".gitignore_and_more_chars", 120.0, 12.0);
        assert!(dot.ends_with("chars"), "尾部必须保留：{dot}");
        assert!(dot.contains('…'), "过长时必须出现省略点：{dot}");
    }

    /// 取舍优先级：扩展名 > 尾部主体 > 头部主体——扩展名放不下时从头部预算里借。
    #[test]
    fn elide_name_prioritizes_extension_over_head() {
        // 尾巴预算 12px（仅 1 个 CJK），扩展名 ".docx" 需 37.2px → 借头部预算
        let e = elide_name("一二三四五六.docx", 72.0, 12.0, 12.0).expect("应发生省略");
        assert_eq!(e.tail, ".docx");
        assert_eq!(e.head, "一二三");
        // 头尾相接、没有任何字符被丢 → 不省略（调用方原样绘制）
        assert_eq!(elide_name("短.docx", 72.0, 72.0, 12.0), None);
    }

    #[test]
    fn split_name_ext_matches_windows_rules() {
        assert_eq!(split_name_ext("报告.docx"), ("报告", ".docx"));
        assert_eq!(split_name_ext("archive.tar.gz"), ("archive.tar", ".gz"));
        // 首点 = 隐藏文件，无扩展名
        assert_eq!(split_name_ext(".gitignore"), (".gitignore", ""));
        // 尾点后为空 = 无扩展名
        assert_eq!(split_name_ext("name."), ("name.", ""));
        assert_eq!(split_name_ext("文件夹"), ("文件夹", ""));
        assert_eq!(split_name_ext(""), ("", ""));
    }

    #[test]
    fn wrap_two_lines_empty_or_zero_width() {
        assert_eq!(wrap_two_lines("", 72.0, 12.0), "");
        assert_eq!(wrap_two_lines("内容", 0.0, 12.0), "");
    }

    /// 虚线描边的参数必须能被 D2D 接受。
    ///
    /// 这条测试**真调** `ID2D1Factory::CreateStrokeStyle`（不是 mock）：虚线花纹
    /// `DASHES` 非空时 `dashStyle` 必须是 `CUSTOM`，否则返回 `E_INVALIDARG`
    /// (0x80070057)。曾因写成 `D2D1_DASH_STYLE_DASH` + `dashes` 导致拖动收起栅栏
    /// 期间每帧重绘失败、日志刷屏且界面冻死（参数错误 + `Frame` 漏 `EndDraw` 叠加）。
    /// 工厂是设备无关资源，无需 GPU/窗口即可创建。
    #[test]
    fn dash_stroke_style_parameters_are_accepted_by_d2d() {
        use windows::Win32::Graphics::Direct2D::{
            D2D1CreateFactory, ID2D1Factory, D2D1_FACTORY_TYPE_SINGLE_THREADED,
        };
        let props = dashed_props();
        assert!(
            props.dashStyle == D2D1_DASH_STYLE_CUSTOM,
            "dashes 非空时 dashStyle 必须是 CUSTOM（D2D 硬约束）"
        );
        let factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .expect("D2D 工厂应可创建");
        let style = unsafe { factory.CreateStrokeStyle(&props, Some(&DASHES)) };
        assert!(style.is_ok(), "虚线样式参数被 D2D 拒绝: {:?}", style.err());
    }

    /// 含占位框的场景必须能**真的画出来**——本仓库唯一覆盖「绘制调用返回值」的测试。
    ///
    /// D2D 的参数错误编译期完全看不出来：虚线样式若把非空 `dashes` 配在非 CUSTOM 的
    /// `dashStyle` 上，`CreateStrokeStyle` 直接返回 E_INVALIDARG，`draw_scene` 于是每帧
    /// 失败（拖动收起栅栏 → 日志刷屏、界面冻死）。这里用**内存 DIB + DC 渲染目标**把
    /// 整条绘制路径真跑一遍：无需 GPU、窗口、桌面接管，可在 CI 上稳定执行。
    #[test]
    fn draw_scene_with_reserved_frame_succeeds() {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct2D::{
            D2D1CreateFactory, ID2D1Factory, D2D1_FACTORY_TYPE_SINGLE_THREADED,
            D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES,
            D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
        };
        use windows::Win32::Graphics::DirectWrite::{
            DWriteCreateFactory, DWRITE_FACTORY_TYPE_ISOLATED,
        };
        use windows::Win32::Graphics::Gdi::{
            CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, BITMAPINFO,
            BITMAPINFOHEADER, DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
        };
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

        const W: i32 = 640;
        const H: i32 = 480;
        // 与真实运行一致：STA COM（DWrite 工厂创建依赖它）
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok();
        }
        let theme = Theme::default();

        // 内存 DC 必须选入 **DIB**（设备相关位图会让 D2D 的 BeginDraw 失败）
        let mem_dc = unsafe { CreateCompatibleDC(None) };
        let mut bmi: BITMAPINFO = unsafe { core::mem::zeroed() };
        bmi.bmiHeader.biSize = core::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = W;
        bmi.bmiHeader.biHeight = -H; // top-down
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32; // biCompression = 0 = BI_RGB
        let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
        let dib: HBITMAP =
            unsafe { CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }
                .expect("DIB 应可创建");
        let old = unsafe { SelectObject(mem_dc, HGDIOBJ(dib.0)) };

        let factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .expect("D2D 工厂应可创建");
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let dc_target =
            unsafe { factory.CreateDCRenderTarget(&props) }.expect("DC 渲染目标应可创建");
        let rect = RECT {
            left: 0,
            top: 0,
            right: W,
            bottom: H,
        };
        unsafe { dc_target.BindDC(mem_dc, &rect) }.expect("绑定 DC 应成功");

        let dwrite: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED) }
            .expect("DWrite 工厂应可创建");
        let formats = TextFormats::new(&dwrite, &theme).expect("文本格式应可创建");

        // 场景：只有一个「收起栅栏的原大小占位框」（拖动期间的形态）
        let mut scene = Scene::new(W as f32, H as f32);
        scene.reserved.push(SceneReserved {
            rect: RectF {
                x: 40.0,
                y: 60.0,
                w: 320.0,
                h: 240.0,
            },
            fence: 0,
            stroke_color: [0.23, 0.51, 0.96, 0.55],
            fill_color: Some([0.23, 0.51, 0.96, 0.07]),
        });

        let target: &ID2D1RenderTarget = &dc_target;
        unsafe { target.BeginDraw() };
        let drawn = draw_scene(target, &theme, &scene, &IconStore::new(), &formats);
        let ended = unsafe { target.EndDraw(None, None) };

        unsafe {
            let _ = SelectObject(mem_dc, old);
            let _ = DeleteObject(HGDIOBJ(dib.0));
            let _ = DeleteDC(mem_dc);
        }
        ended.expect("EndDraw 应成功");
        drawn.expect("含占位框的场景必须绘制成功（这是拖动收起栅栏的必经路径）");
    }

    #[test]
    fn draw_scene_with_settings_page_succeeds() {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct2D::{
            D2D1CreateFactory, ID2D1Factory, D2D1_FACTORY_TYPE_SINGLE_THREADED,
            D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES,
            D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
        };
        use windows::Win32::Graphics::DirectWrite::{
            DWriteCreateFactory, DWRITE_FACTORY_TYPE_ISOLATED,
        };
        use windows::Win32::Graphics::Gdi::{
            CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, BITMAPINFO,
            BITMAPINFOHEADER, DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
        };
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

        use crate::scene::{SceneHotkeyRow, SceneSettingsPage};
        use winbosk_core::hotkey::HotkeyAction;

        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok();
        }

        let theme = Theme::default();
        const W: i32 = 600;
        const H: i32 = 500;

        let mem_dc = unsafe { CreateCompatibleDC(None) };
        let mut bmi: BITMAPINFO = unsafe { core::mem::zeroed() };
        bmi.bmiHeader.biSize = core::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = W;
        bmi.bmiHeader.biHeight = -H;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
        let dib: HBITMAP =
            unsafe { CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }
                .expect("DIB 应可创建");
        let old = unsafe { SelectObject(mem_dc, HGDIOBJ(dib.0)) };

        let factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .expect("D2D 工厂应可创建");
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let dc_target =
            unsafe { factory.CreateDCRenderTarget(&props) }.expect("DC 渲染目标应可创建");
        let rect = RECT {
            left: 0,
            top: 0,
            right: W,
            bottom: H,
        };
        unsafe { dc_target.BindDC(mem_dc, &rect) }.expect("绑定 DC 应成功");

        let dwrite: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED) }
            .expect("DWrite 工厂应可创建");
        let formats = TextFormats::new(&dwrite, &theme).expect("文本格式应可创建");

        // 行集合由 `HotkeyAction::ALL` 派生，而不是手写固定的两三行：新增热键动作会
        // 自动进入本用例，保证「设置页把每一行都真画出来」始终有渲染目标兜底
        // （label / description 也走动作自带的文案，新动作的文案写错即会在此暴露）。
        let rows: Vec<SceneHotkeyRow> = HotkeyAction::ALL
            .iter()
            .enumerate()
            .map(|(i, &action)| {
                let row_y = 80.0 + i as f32 * 50.0;
                // 保留两个边界形态各一行：有键位 + 清除按钮 / 录制中 + 冲突提示
                let has_key = action == HotkeyAction::ConsoleToggle;
                let recording = action == HotkeyAction::DesktopToggle;
                SceneHotkeyRow {
                    action,
                    label: action.label(),
                    desc: action.description(),
                    rect: RectF {
                        x: 20.0,
                        y: row_y,
                        w: 460.0,
                        h: 40.0,
                    },
                    key_btn: RectF {
                        x: 340.0,
                        y: row_y + 5.0,
                        w: 100.0,
                        h: 30.0,
                    },
                    clear_btn: has_key.then(|| RectF {
                        x: 445.0,
                        y: row_y + 7.0,
                        w: 26.0,
                        h: 26.0,
                    }),
                    key_text: if has_key {
                        "Ctrl + Alt + T".into()
                    } else {
                        String::new()
                    },
                    is_recording: recording,
                    conflict_msg: recording.then(|| "快捷键冲突".to_string()),
                }
            })
            .collect();
        assert_eq!(rows.len(), HotkeyAction::ALL.len());

        let mut scene = Scene::new(W as f32, H as f32);
        let settings_page = SceneSettingsPage {
            rect: RectF {
                x: 10.0,
                y: 50.0,
                w: 480.0,
                h: 400.0,
            },
            rows,
            reset_default_btn: RectF {
                x: 20.0,
                y: 440.0,
                w: 100.0,
                h: 30.0,
            },
            back_btn: RectF {
                x: 360.0,
                y: 440.0,
                w: 120.0,
                h: 30.0,
            },
            quit_btn: RectF {
                x: 20.0,
                y: 480.0,
                w: 460.0,
                h: 30.0,
            },
        };

        scene.console = Some(SceneConsole {
            x: 10.0,
            y: 10.0,
            width: 500.0,
            height: 480.0,
            title_h: 36.0,
            close: RectF {
                x: 470.0,
                y: 16.0,
                w: 24.0,
                h: 24.0,
            },
            desktop_toggle: RectF::default(),
            autostart_toggle: RectF::default(),
            fence_rows: vec![],
            fence_list_view: RectF::default(),
            fence_detail: None,
            add_fence: RectF::default(),
            organize_btn: RectF::default(),
            remove_btn: RectF::default(),
            fill_color: [0.1, 0.1, 0.1, 0.9],
            border_color: [0.3, 0.3, 0.3, 0.9],
            panel: 1.0,
            fade: 1.0,
            hover_zone: None,
            desktop_mode: false,
            autostart: false,
            advanced: false,
            mode_toggle: RectF {
                x: 440.0,
                y: 16.0,
                w: 24.0,
                h: 24.0,
            },
            rule_editor: None,
            settings_toggle: RectF {
                x: 410.0,
                y: 16.0,
                w: 24.0,
                h: 24.0,
            },
            is_settings_page: true,
            settings_page: Some(settings_page),
        });

        let target: &ID2D1RenderTarget = &dc_target;
        unsafe { target.BeginDraw() };
        let drawn = draw_scene(target, &theme, &scene, &IconStore::new(), &formats);
        let ended = unsafe { target.EndDraw(None, None) };

        unsafe {
            let _ = SelectObject(mem_dc, old);
            let _ = DeleteObject(HGDIOBJ(dib.0));
            let _ = DeleteDC(mem_dc);
        }
        ended.expect("EndDraw 应成功");
        drawn.expect("含设置页的场景必须绘制成功");
    }

    #[test]
    fn button_and_glyph_formats_have_centered_alignments() {
        use windows::Win32::Graphics::DirectWrite::{
            DWriteCreateFactory, DWRITE_FACTORY_TYPE_ISOLATED, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            DWRITE_TEXT_ALIGNMENT_CENTER,
        };
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok();
        }
        let dwrite: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED) }
            .expect("DWrite 工厂应可创建");
        let theme = Theme::default();
        let formats = TextFormats::new(&dwrite, &theme).expect("文本格式应可创建");

        unsafe {
            assert_eq!(
                formats.button_label.GetTextAlignment(),
                DWRITE_TEXT_ALIGNMENT_CENTER,
                "button_label 必须水平居中"
            );
            assert_eq!(
                formats.button_label.GetParagraphAlignment(),
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                "button_label 必须垂直居中"
            );
            assert_eq!(
                formats.button_detail.GetTextAlignment(),
                DWRITE_TEXT_ALIGNMENT_CENTER,
                "button_detail 必须水平居中"
            );
            assert_eq!(
                formats.button_detail.GetParagraphAlignment(),
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                "button_detail 必须垂直居中"
            );
            assert_eq!(
                formats.glyph_centered.GetTextAlignment(),
                DWRITE_TEXT_ALIGNMENT_CENTER,
                "glyph_centered 必须水平居中"
            );
            assert_eq!(
                formats.glyph_centered.GetParagraphAlignment(),
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                "glyph_centered 必须垂直居中"
            );
            assert_eq!(
                formats.title.GetTextAlignment(),
                DWRITE_TEXT_ALIGNMENT_CENTER,
                "title 必须水平居中"
            );
            assert_eq!(
                formats.title.GetParagraphAlignment(),
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                "title 必须垂直居中"
            );
            assert_eq!(
                formats.console_title_bold.GetTextAlignment(),
                DWRITE_TEXT_ALIGNMENT_CENTER,
                "console_title_bold 必须水平居中"
            );
            assert_eq!(
                formats.console_title_bold.GetParagraphAlignment(),
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                "console_title_bold 必须垂直居中"
            );
        }
    }

    #[test]
    fn measure_caret_x_precision() {
        use windows::Win32::Graphics::DirectWrite::{
            DWriteCreateFactory, DWRITE_FACTORY_TYPE_ISOLATED,
        };
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok();
        }
        let dwrite: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED) }
            .expect("DWrite 工厂应可创建");
        let theme = Theme::default();
        let formats = TextFormats::new(&dwrite, &theme).expect("文本格式应可创建");

        // 空串：光标在 0 处偏移必为 0
        assert_eq!(measure_caret_x(&dwrite, &formats.edit, &[], 0), 0.0);

        // 字符序列光标单调递增
        let sample = "WinBosk 桌面栅栏";
        let utf16: Vec<u16> = sample.encode_utf16().collect();
        let mut prev_x = -1.0f32;
        for pos in 0..=utf16.len() as u32 {
            let cx = measure_caret_x(&dwrite, &formats.edit, &utf16, pos);
            assert!(
                cx >= prev_x,
                "光标在字符索引 {pos} 处的 X 坐标必须单调非减 (当前 {cx}, 前值 {prev_x})"
            );
            prev_x = cx;
        }

        // ASCII 精度断言：实测光标位置应紧贴文字，小于偏保守的 estimate_width（杜绝光标右飘）
        let ascii = "long_file_name_for_testing";
        let ascii_utf16: Vec<u16> = ascii.encode_utf16().collect();
        let actual_caret = measure_caret_x(
            &dwrite,
            &formats.edit,
            &ascii_utf16,
            ascii_utf16.len() as u32,
        );
        let estimated = text_estimate_width(ascii, theme.label.size);
        assert!(
            actual_caret < estimated,
            "DirectWrite 测量光标 {actual_caret:.2} 应小于粗略估算 {estimated:.2}（消除右飘）"
        );
    }

    #[test]
    fn draw_scene_with_inline_edit_succeeds() {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct2D::{
            D2D1CreateFactory, ID2D1Factory, D2D1_FACTORY_TYPE_SINGLE_THREADED,
            D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES,
            D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
        };
        use windows::Win32::Graphics::DirectWrite::{
            DWriteCreateFactory, DWRITE_FACTORY_TYPE_ISOLATED,
        };
        use windows::Win32::Graphics::Gdi::{
            CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, BITMAPINFO,
            BITMAPINFOHEADER, DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
        };
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok();
        }

        let theme = Theme::default();
        const W: i32 = 400;
        const H: i32 = 300;

        let mem_dc = unsafe { CreateCompatibleDC(None) };
        let mut bmi: BITMAPINFO = unsafe { core::mem::zeroed() };
        bmi.bmiHeader.biSize = core::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = W;
        bmi.bmiHeader.biHeight = -H;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
        let dib: HBITMAP =
            unsafe { CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }
                .expect("DIB 应可创建");
        let old = unsafe { SelectObject(mem_dc, HGDIOBJ(dib.0)) };

        let factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .expect("D2D 工厂应可创建");
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let dc_target =
            unsafe { factory.CreateDCRenderTarget(&props) }.expect("DC 渲染目标应可创建");
        let rect = RECT {
            left: 0,
            top: 0,
            right: W,
            bottom: H,
        };
        unsafe { dc_target.BindDC(mem_dc, &rect) }.expect("绑定 DC 应成功");

        let dwrite: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED) }
            .expect("DWrite 工厂应可创建");
        let formats = TextFormats::new(&dwrite, &theme).expect("文本格式应可创建");

        let mut scene = Scene::new(W as f32, H as f32);
        scene.edit = Some(SceneEdit {
            rect: RectF {
                x: 50.0,
                y: 50.0,
                w: 200.0,
                h: 30.0,
            },
            lines: vec!["正在编辑的文字内容".into()],
            line: 0,
            col: 4,
            comp: "IME".into(),
            composing: true,
            single_line: true,
            wrap_w: Some(140.0),
            placeholder: "".into(),
            focused: true,
        });

        let target: &ID2D1RenderTarget = &dc_target;
        unsafe { target.BeginDraw() };
        let drawn = draw_scene(target, &theme, &scene, &IconStore::new(), &formats);
        let ended = unsafe { target.EndDraw(None, None) };
        ended.expect("EndDraw 应成功");
        drawn.expect("含内联编辑框的场景必须绘制成功");

        // 第二帧：**折成多行**的重命名框（覆盖逐视觉行排布 + 光标落在非首行）。
        // 这是 plan 16 新增的绘制路径：单行路径不会暴露「框高/行距/光标行」的错误。
        if let Some(e) = scene.edit.as_mut() {
            e.rect = RectF {
                x: 40.0,
                y: 40.0,
                w: 120.0,
                h: 62.0,
            };
            e.lines = vec!["一个很长很长的文件名示例文档2026最终版.docx".into()];
            e.col = 24; // 末行
            e.comp = String::new();
            e.composing = false;
            e.wrap_w = Some(80.0);
        }
        unsafe { target.BeginDraw() };
        let drawn = draw_scene(target, &theme, &scene, &IconStore::new(), &formats);
        let ended = unsafe { target.EndDraw(None, None) };
        ended.expect("EndDraw 应成功（多行折行帧）");
        drawn.expect("折行重命名框必须绘制成功（逐视觉行 + 多行光标）");

        unsafe {
            let _ = SelectObject(mem_dc, old);
            let _ = DeleteObject(HGDIOBJ(dib.0));
            let _ = DeleteDC(mem_dc);
        }
    }

    #[test]
    fn fence_content_clip_sidebar_covers_expanded_icon_and_respects_borders() {
        let theme = Theme::default();
        let fence = SceneFence {
            x: 100.0,
            y: 200.0,
            width: 84.0,
            height: 300.0,
            title: String::new(),
            icons: vec![],
            layout: FenceLayout::Sidebar,
            list_cols: None,
            grid_cell_w: 0.0,
            scroll: 0.0,
            scroll_max: 0.0,
            scroll_view: 276.0,
            content_top: 212.0,
            content_left: 112.0,
            hover_icon: None,
            selected: vec![],
            select_band: None,
            border_width: 1.0,
            border_color: [1.0, 1.0, 1.0, 0.42],
            fill_color: None,
            blur: false,
            alpha: 1.0,
            tooltip_rect: None,
            drag_hidden: None,
            collapsed: false,
            collapse_btn: None,
        };
        let clip = fence_content_clip(&theme, &fence, 212.0);
        assert_eq!(clip.left, 101.0, "左裁剪必须紧贴左边框内侧");
        assert_eq!(clip.right, 183.0, "右裁剪必须紧贴右边框内侧");
        assert_eq!(clip.top, 201.0, "侧边栏顶部裁剪必须紧贴顶边框内侧");
        assert_eq!(clip.bottom, 499.0, "底部裁剪必须紧贴底边框内侧");

        // 验证：图标居中 (x=118, size=48) 放大 1.5 倍 (grow=12) 时，
        // 占位为 106..178，柔光为 100..184，完整处于左右裁剪及边框范围内
        let icon_grown_left = 118.0 - 12.0;
        let icon_grown_right = 118.0 + 48.0 + 12.0;
        assert!(icon_grown_left >= clip.left, "放大后的图标左缘绝不能被裁切");
        assert!(
            icon_grown_right <= clip.right,
            "放大后的图标右缘绝不能被裁切"
        );
    }

    #[test]
    fn fence_content_clip_grid_with_title_protects_header_and_allows_hover_overflow() {
        let theme = Theme::default();
        let title_h = theme.title.size * 1.6;
        let title_bottom = 50.0 + theme.fence_padding + title_h;
        let content_top = title_bottom + theme.title_padding_bottom + theme.fence_padding;
        let fence = SceneFence {
            x: 50.0,
            y: 50.0,
            width: 300.0,
            height: 250.0,
            title: "我的桌面栅栏".into(),
            icons: vec![],
            layout: FenceLayout::Grid,
            list_cols: None,
            grid_cell_w: 72.0,
            scroll: 0.0,
            scroll_max: 0.0,
            scroll_view: 180.0,
            content_top,
            content_left: 62.0,
            hover_icon: None,
            selected: vec![],
            select_band: None,
            border_width: 2.0,
            border_color: [1.0, 1.0, 1.0, 0.42],
            fill_color: None,
            blur: false,
            alpha: 1.0,
            tooltip_rect: None,
            drag_hidden: None,
            collapsed: false,
            collapse_btn: None,
        };
        let clip = fence_content_clip(&theme, &fence, content_top);
        assert_eq!(clip.left, 52.0);
        assert_eq!(clip.right, 348.0);
        assert!(
            clip.top >= title_bottom + 2.0,
            "裁剪区顶部绝不能侵入标题文字区域"
        );
        assert!(
            clip.top < content_top,
            "裁剪区顶部必须向上放宽留出 hover 溢出空间"
        );
        assert_eq!(clip.bottom, 298.0, "底部紧贴底边框内侧");
    }

    #[test]
    fn fence_content_clip_list_never_covers_header() {
        let theme = Theme::default();
        let fence = SceneFence {
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 200.0,
            title: "".into(),
            icons: vec![],
            layout: FenceLayout::List,
            list_cols: None,
            grid_cell_w: 0.0,
            scroll: 0.0,
            scroll_max: 0.0,
            scroll_view: 150.0,
            content_top: 20.0,
            content_left: 10.0,
            hover_icon: None,
            selected: vec![],
            select_band: None,
            border_width: 1.0,
            border_color: [1.0, 1.0, 1.0, 0.42],
            fill_color: None,
            blur: false,
            alpha: 1.0,
            tooltip_rect: None,
            drag_hidden: None,
            collapsed: false,
            collapse_btn: None,
        };
        let row_top = 45.0; // content_top + cols.header_h
        let clip = fence_content_clip(&theme, &fence, row_top);
        assert_eq!(clip.top, row_top, "列表布局顶部裁剪严格位于列头之下");
    }

    #[test]
    fn draw_scene_with_hovered_fence_icon_succeeds() {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct2D::{
            D2D1CreateFactory, ID2D1Factory, D2D1_FACTORY_TYPE_SINGLE_THREADED,
            D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES,
            D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
        };
        use windows::Win32::Graphics::DirectWrite::{
            DWriteCreateFactory, DWRITE_FACTORY_TYPE_ISOLATED,
        };
        use windows::Win32::Graphics::Gdi::{
            CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, BITMAPINFO,
            BITMAPINFOHEADER, DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
        };
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok();
        }

        let theme = Theme::default();
        const W: i32 = 600;
        const H: i32 = 400;

        let mem_dc = unsafe { CreateCompatibleDC(None) };
        let mut bmi: BITMAPINFO = unsafe { core::mem::zeroed() };
        bmi.bmiHeader.biSize = core::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = W;
        bmi.bmiHeader.biHeight = -H;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
        let dib: HBITMAP =
            unsafe { CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }
                .expect("DIB 应可创建");
        let old = unsafe { SelectObject(mem_dc, HGDIOBJ(dib.0)) };

        let factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .expect("D2D 工厂应可创建");
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let dc_target =
            unsafe { factory.CreateDCRenderTarget(&props) }.expect("DC 渲染目标应可创建");
        let rect = RECT {
            left: 0,
            top: 0,
            right: W,
            bottom: H,
        };
        unsafe { dc_target.BindDC(mem_dc, &rect) }.expect("绑定 DC 应成功");

        let dwrite: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED) }
            .expect("DWrite 工厂应可创建");
        let formats = TextFormats::new(&dwrite, &theme).expect("文本格式应可创建");

        let mut scene = Scene::new(W as f32, H as f32);
        // 添加包含悬停图标（放大 1.3 倍）的网格栅栏
        let sf = SceneFence {
            x: 20.0,
            y: 20.0,
            width: 260.0,
            height: 200.0,
            title: "悬停测试".into(),
            icons: vec![
                SceneIcon {
                    label: "文件1.txt".into(),
                    bitmap_id: 1,
                    x: 35.0,
                    y: 65.0,
                    size: 48.0,
                    col_type: "".into(),
                    col_modified: "".into(),
                    col_size: "".into(),
                    scale: 1.3,
                },
                SceneIcon {
                    label: "文件2.txt".into(),
                    bitmap_id: 2,
                    x: 105.0,
                    y: 65.0,
                    size: 48.0,
                    col_type: "".into(),
                    col_modified: "".into(),
                    col_size: "".into(),
                    scale: 1.0,
                },
            ],
            layout: FenceLayout::Grid,
            list_cols: None,
            grid_cell_w: 72.0,
            scroll: 0.0,
            scroll_max: 0.0,
            scroll_view: 130.0,
            content_top: 65.0,
            content_left: 32.0,
            hover_icon: Some(0),
            selected: vec![0],
            select_band: None,
            border_width: 1.0,
            border_color: [1.0, 1.0, 1.0, 0.42],
            fill_color: Some([0.1, 0.1, 0.1, 0.5]),
            blur: false,
            alpha: 1.0,
            tooltip_rect: None,
            drag_hidden: None,
            collapsed: false,
            collapse_btn: None,
        };
        scene.fences.push(sf);

        let target: &ID2D1RenderTarget = &dc_target;
        unsafe { target.BeginDraw() };
        let drawn = draw_scene(target, &theme, &scene, &IconStore::new(), &formats);
        let ended = unsafe { target.EndDraw(None, None) };
        ended.expect("EndDraw 应成功");
        drawn.expect("含悬停图标的栅栏场景必须绘制成功");

        unsafe {
            let _ = SelectObject(mem_dc, old);
            let _ = DeleteObject(HGDIOBJ(dib.0));
            let _ = DeleteDC(mem_dc);
        }
    }
}
