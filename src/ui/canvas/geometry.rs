//! 画布几何计算：图块位置、接缝热区、拉框相交。
//!
//! 这里只有纯数值计算，不碰界面、不碰应用状态，方便单独测试。

use std::collections::HashMap;

use gpui::{Pixels, Point, Size, point};

use crate::imaging::crop::{self, CropBand};
use crate::imaging::layout;
use crate::app::ManualEdge;
use crate::model::{ItemId, Mode, Project};
use crate::ui::tokens::{self, SEAM_HOTZONE, space};

/// 指针贴近视口边缘时的自动滚动强度，每个轴独立，取值为 -1.0 到 1.0。
///
/// 正数表示把内容往右下推（滚动偏移回升到 0），负数表示往左上推，0 表示不在边缘带里。
/// 绝对值随指针越靠边而增大，拖动时是平滑加速，不会一进边缘就满速。
pub fn auto_scroll_intensity(pointer: Point<f32>, viewport: Size<f32>, edge: f32) -> (f32, f32) {
    (
        axis_scroll_intensity(pointer.x, viewport.width, edge),
        axis_scroll_intensity(pointer.y, viewport.height, edge),
    )
}

fn axis_scroll_intensity(position: f32, extent: f32, edge: f32) -> f32 {
    if extent <= 0.0 || edge <= 0.0 {
        return 0.0;
    }
    // 视口很窄时边缘带不能宽过一半，否则整块视口都在推。
    let band = edge.min(extent / 2.0);
    if position < band {
        ((band - position.max(0.0)) / band).clamp(0.0, 1.0)
    } else if position > extent - band {
        (-((position.min(extent) - (extent - band)) / band)).clamp(-1.0, 0.0)
    } else {
        0.0
    }
}

/// 一个矩形，坐标单位是屏幕像素。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Rect { x, y, w, h }
    }

    /// 由任意两个对角点得到一个规整矩形（左上角 + 正数宽高）。
    pub fn from_corners(a: Point<f32>, b: Point<f32>) -> Self {
        Rect {
            x: a.x.min(b.x),
            y: a.y.min(b.y),
            w: (b.x - a.x).abs(),
            h: (b.y - a.y).abs(),
        }
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    pub fn contains(&self, point: Point<f32>) -> bool {
        point.x >= self.x
            && point.x <= self.right()
            && point.y >= self.y
            && point.y <= self.bottom()
    }

    /// 两个矩形是否有面积重叠。只碰一条边不算碰到。
    pub fn intersects(&self, other: &Rect) -> bool {
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }

    /// 两个矩形在水平方向的重叠长度。
    pub fn overlap_x(&self, other: &Rect) -> f32 {
        self.right().min(other.right()) - self.x.max(other.x)
    }

    /// 两个矩形在竖直方向的重叠长度。
    pub fn overlap_y(&self, other: &Rect) -> f32 {
        self.bottom().min(other.bottom()) - self.y.max(other.y)
    }
}

/// 接缝的方向：上下相邻的两张图之间是横线，左右相邻的是竖线。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeamAxis {
    /// 两张图上下相邻，接缝横着铺开
    Vertical,
    /// 两张图左右相邻，接缝竖着铺开
    Horizontal,
}

/// 两张图之间的一条接缝。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Seam {
    /// 稳定的序号，用作界面元素 id
    pub index: usize,
    /// 接缝亮线占的长条，画在两张图的交界处
    pub rect: Rect,
    pub axis: SeamAxis,
    /// 长条中心线：上下相邻是 y，左右相邻是 x
    pub center: f32,
}

/// 画布上的一块图。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CanvasEntry {
    pub id: ItemId,
    pub band: CropBand,
    pub rect: Rect,
    pub display_width: f32,
    pub display_height: f32,
    /// 这一块是拖动排序时的落点占位：按临时顺序排在图块之间，画得半透明。
    pub is_placeholder: bool,
}

/// 拖动排序时，排版要如何对待被拖的那张图。
#[derive(Clone, Debug, Default, PartialEq)]
pub enum DragPreview {
    /// 没有拖动
    #[default]
    None,
    /// 暂时摘掉（算落点、换算坐标时用「其余图片已经合拢」的排版）
    Hidden(ItemId),
    /// 按临时顺序保留在图块之间，画成半透明占位。
    /// `moving` 是这次一起拖动的整组图（单选时只有一张），重排时必须整组一起动，
    /// 组内相对顺序保持不变。
    Placeholder {
        id: ItemId,
        moving: Vec<ItemId>,
        before: Option<ItemId>,
    },
    /// 整列/整行交换后的预览：按给定顺序和版式排版，被拖的那张画成半透明占位。
    /// 预览和落点判定都用它，保证图块位置一致。携带 Vec，故不再是 Copy。
    Swapped {
        id: ItemId,
        order: Vec<ItemId>,
        layout: crate::model::LayoutTarget,
    },
}

/// 一条轴上钉住的东西。
///
/// 裁剪拖动时，「拖哪条边就钉住那条边的对面」：拖上边钉被拖那张的下边、
/// 拖下边钉它的上边，左右同理。这样被拖的裁剪线始终跟着指针走，画布需要
/// 移动时只朝被拖的那一侧伸缩，对面留在原来的屏幕位置。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AxisPin {
    /// 钉住画布起点（上边/左边）：值就是按下时的留白，不随作品尺寸变。
    Canvas(f32),
    /// 钉住某张图的一条边。
    ///
    /// `start` 是按下时「留白 + 那条边在画布里的位置」（滚动内容坐标）。
    /// 拖动中按当前排版重算那条边在哪，留白跟着变，它就在屏幕上不动。
    Edge {
        id: ItemId,
        edge: ManualEdge,
        start: f32,
    },
}

impl AxisPin {
    /// 这条轴此刻的留白（钉住的边到滚动内容顶端的距离）。
    fn padding(&self, layout: &CanvasLayout) -> f32 {
        match *self {
            AxisPin::Canvas(value) => value,
            AxisPin::Edge { id, edge, start } => match layout.pinned_edge(id, edge) {
                Some(position) => (start - position).max(0.0),
                // 拖动中的图一定在排版里；真拿不到时退回 0，不让留白算出 NaN。
                None => 0.0,
            },
        }
    }

    /// 留白收到 0 之后还差的那一截（负值），交给滚动补。
    fn overflow(&self, layout: &CanvasLayout) -> f32 {
        match *self {
            AxisPin::Canvas(_) => 0.0,
            AxisPin::Edge { id, edge, start } => match layout.pinned_edge(id, edge) {
                Some(position) => (start - position).min(0.0),
                None => 0.0,
            },
        }
    }
}

/// 裁剪拖动期间钉住的两个方向。
///
/// 被拖边所在的那条轴钉住它的对面，另一条轴钉住画布起点，所以竖直拖动时
/// 画面不会横向漂、横向拖动时不会纵向漂。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameAnchor {
    pub vertical: AxisPin,
    pub horizontal: AxisPin,
}

/// 一整张画布的布局结果。
#[derive(Clone, Debug)]
pub struct CanvasLayout {
    pub entries: Vec<CanvasEntry>,
    pub seams: Vec<Seam>,
    pub width: f32,
    pub height: f32,
    /// 设置里的缝隙像素（0 表示没有缝隙）
    pub gap_px: u32,
    /// 缝隙在屏幕上的高度（已经按缩放换算）
    pub gap_display: f32,
    /// 整幅成品画布的显示比例：显示像素 / 输出像素。
    pub scale: f32,
    /// 这个比例是自动适应算出来的，还是用户定死的。
    pub view: tokens::ViewScale,
    pub mode: Mode,
    /// 裁剪拖动期间钉住的画布边。
    ///
    /// 平时作品上下居中、左右居中，尺寸一变两边一起动；拖动裁剪线时改成钉住
    /// 对边，让画面只朝被拖的那条边伸缩。拖动开始时钉一次，全程不变。
    frozen_frame: Option<FrameAnchor>,
    /// 裁剪拖动期间撑住滚动内容的下限 `(横向内容宽, 纵向内容高)`。
    ///
    /// 裁剪让作品变小，滚动区的内容跟着变矮，GPUI 每一帧重排都会把滚动偏移夹
    /// 回新范围（`vendor/gpui/src/elements/div.rs` 的 `clamp_scroll_position`），
    /// 画面于是被一股一股地拽向作品开头。拖动期间按按下时的范围撑住内容尺寸，
    /// 夹紧就不会发生。
    frozen_content: Option<(f32, f32)>,
}

/// 这次绘制的显示比例：自动适应按整幅成品画布适配窗口可用区域，手动比例直接用
/// 用户定下的比值。
///
/// `canvas_w` / `canvas_h` 是成品画布的输出像素尺寸。手动比例不看画布，窗口和
/// 成品尺寸都改不动它。
fn resolve_scale(
    view: tokens::ViewScale,
    canvas_w: f32,
    canvas_h: f32,
    viewport: Size<Pixels>,
) -> f32 {
    match view.mode.manual() {
        Some(scale) => tokens::clamp_manual_scale(scale),
        None => tokens::fit_canvas_scale(canvas_w, canvas_h, viewport),
    }
}

/// 一张图都还不能显示时的显示比例：没有画布可适配，自动适应按 100%；手动比例
/// 照旧用用户定下的值，缩放胶囊的读数和「1:1」高亮才能和 `scale_mode` 一致。
fn no_canvas_scale(view: tokens::ViewScale) -> f32 {
    match view.mode.manual() {
        Some(scale) => tokens::clamp_manual_scale(scale),
        None => 1.0,
    }
}

impl CanvasLayout {
    /// `preview` 是拖动中的临时排版：`Hidden` 把正在拖动的那张图摘掉，后面的图就
    /// 立刻顶上来；`Placeholder` / `Swapped` 按临时顺序和图块占位排。
    ///
    /// `view` 决定显示比例怎么来：自动适应把整幅成品画布适配到 `viewport` 的可用
    /// 区域（见 `tokens::fit_canvas_scale`），手动比例直接用它自己。
    pub fn new(
        project: &Project,
        view: tokens::ViewScale,
        preview: DragPreview,
        viewport: Size<Pixels>,
    ) -> Self {
        let all = crop::resolve(project);
        // 先按真实顺序把每张图和它的裁剪结果配好；预览只调整顺序、不重算裁剪
        // —— 字幕模式「第一张保留主体」必须按真实首张判定，否则拖动时会闪。
        let mut paired: Vec<(&crate::model::Item, crop::Inclusion)> =
            project.items.iter().zip(all).collect();
        // Swapped 预览要用的版式；默认是项目当前版式。
        let mut preview_layout = project.settings.layout;
        let placeholder_id = match preview {
            DragPreview::None => None,
            DragPreview::Hidden(id) => {
                paired.retain(|(item, _)| item.id != id);
                None
            }
            DragPreview::Placeholder { id, moving, before } => {
                let ids: Vec<ItemId> = paired.iter().map(|(item, _)| item.id).collect();
                // 落点算到被拖组自己的图上时保持原序。此时 apply_drop 也会因落点
                // 落在组内而放弃重排，预览必须跟着一致，否则拖动中会把跨列/跨行
                // 选中的组挤成连续块，看起来像整行突然变成一列。
                // 落点算到被拖组自己的图上时保持原序。此时 apply_drop 也会因落点
                // 落在组内而放弃重排，预览必须跟着一致，否则拖动中会把跨列/跨行
                // 选中的组挤成连续块，看起来像整行突然变成一列。
                let order = if before.is_some_and(|target| moving.contains(&target)) {
                    ids.clone()
                } else {
                    crate::model::reorder_ids(&ids, &moving, before)
                };
                let mut by_id: HashMap<ItemId, (&crate::model::Item, crop::Inclusion)> =
                    paired.into_iter().map(|(item, inc)| (item.id, (item, inc))).collect();
                paired = order
                    .into_iter()
                    .filter_map(|id| by_id.remove(&id))
                    .collect();
                Some(id)
            }
            DragPreview::Swapped { id, order, layout } => {
                let mut by_id: HashMap<ItemId, (&crate::model::Item, crop::Inclusion)> =
                    paired.into_iter().map(|(item, inc)| (item.id, (item, inc))).collect();
                paired = order
                    .into_iter()
                    .filter_map(|id| by_id.remove(&id))
                    .collect();
                preview_layout = layout;
                Some(id)
            }
        };
        let items: Vec<&crate::model::Item> = paired.iter().map(|(item, _)| *item).collect();
        let inclusions: Vec<crop::Inclusion> = paired.iter().map(|(_, inc)| *inc).collect();
        let gap_px = project.settings.gap.effective_px();
        // 显示比例一律按整幅成品画布适配窗口的可用区域，不看每张图自己的尺寸：
        // 字幕模式把竖着拼起来的总宽总高当成画布，排版模式用排版后的画布尺寸。
        // 两种模式走同一条规则，同一份成品显示出来一样大。
        match project.mode {
            Mode::Subtitle => {
                let mut raw: Vec<(ItemId, CropBand, u32)> = Vec::new();
                for (index, item) in items.iter().enumerate() {
                    let Some(inclusion) = inclusions.get(index).copied() else {
                        continue;
                    };
                    let Some((width, _)) = inclusion.output_size(item) else {
                        continue;
                    };
                    raw.push((item.id, inclusion.band_for(item), width.max(1)));
                }
                if raw.is_empty() {
                    // 一张都还不能显示（空作品、或者全在识别中）：没有画布可适配，
                    // 自动适应按 100%，手动比例照旧用用户定下的值。
                    return CanvasLayout {
                        entries: Vec::new(),
                        seams: Vec::new(),
                        width: 0.0,
                        height: 0.0,
                        gap_px,
                        gap_display: 0.0,
                        scale: no_canvas_scale(view),
                        view,
                        mode: project.mode,
                        frozen_frame: None,
                        frozen_content: None,
                    };
                }
                let output_width = raw.iter().map(|(_, _, width)| *width).max().unwrap_or(1);
                // 每张按宽度拉齐到最宽那张，高度同比换算，和 compose_subtitle 保持一致。
                let heights: Vec<u32> = raw
                    .iter()
                    .map(|(_, band, width)| {
                        (band.height() as u64 * output_width as u64 / (*width).max(1) as u64).max(1)
                            as u32
                    })
                    .collect();
                // 整幅成品画布：宽取最宽的那张，高是每张高度加上图与图的缝隙。
                let total_gap = gap_px as f32 * raw.len().saturating_sub(1) as f32;
                let canvas_height =
                    heights.iter().map(|height| *height as f32).sum::<f32>() + total_gap;
                let scale = resolve_scale(view, output_width as f32, canvas_height, viewport);
                let display_width = output_width as f32 * scale;
                let gap_display = gap_px as f32 * scale;
                let mut entries = Vec::with_capacity(raw.len());
                let mut y = 0.0f32;
                for (index, (id, band, _)) in raw.iter().enumerate() {
                    let display_height = heights[index] as f32 * scale;
                    entries.push(CanvasEntry {
                        id: *id,
                        band: *band,
                        rect: Rect::new(0.0, y, display_width, display_height),
                        display_width,
                        display_height,
                        is_placeholder: placeholder_id == Some(*id),
                    });
                    y += display_height;
                    if index + 1 < raw.len() {
                        y += gap_display;
                    }
                }
                let height = y;
                let seams = compute_seams(&entries, gap_display);
                CanvasLayout {
                    entries,
                    seams,
                    width: display_width,
                    height,
                    gap_px,
                    gap_display,
                    scale,
                    view,
                    mode: project.mode,
                    frozen_frame: None,
                    frozen_content: None,
                }
            }
            Mode::Layout => {
                let mut sizes = Vec::new();
                let mut included: Vec<(ItemId, CropBand)> = Vec::new();
                for (index, item) in items.iter().enumerate() {
                    let Some(inclusion) = inclusions.get(index).copied() else {
                        continue;
                    };
                    let Some(size) = inclusion.output_size(item) else {
                        continue;
                    };
                    sizes.push(size);
                    included.push((item.id, inclusion.band_for(item)));
                }
                if sizes.is_empty() {
                    // 同字幕模式：没有画布可适配，自动适应按 100%，手动比例照旧。
                    return CanvasLayout {
                        entries: Vec::new(),
                        seams: Vec::new(),
                        width: 0.0,
                        height: 0.0,
                        gap_px,
                        gap_display: 0.0,
                        scale: no_canvas_scale(view),
                        view,
                        mode: project.mode,
                        frozen_frame: None,
                        frozen_content: None,
                    };
                }
                let result = layout::arrange(&sizes, preview_layout, gap_px);
                // 整幅成品画布直接适配可用区域：循环排版把图放大铺满整行整列之后，
                // 画布尺寸就是铺满后的尺寸，和横排、竖排、比例排版走同一条规则。
                let scale = resolve_scale(
                    view,
                    result.canvas_w as f32,
                    result.canvas_h as f32,
                    viewport,
                );
                let gap_display = gap_px as f32 * scale;
                let mut entries = Vec::with_capacity(result.placements.len());
                for placement in &result.placements {
                    let Some((id, band)) = included.get(placement.item).copied() else {
                        continue;
                    };
                    entries.push(CanvasEntry {
                        id,
                        band,
                        rect: Rect::new(
                            placement.x as f32 * scale,
                            placement.y as f32 * scale,
                            placement.w as f32 * scale,
                            placement.h as f32 * scale,
                        ),
                        display_width: placement.w as f32 * scale,
                        display_height: placement.h as f32 * scale,
                        is_placeholder: placeholder_id == Some(id),
                    });
                }
                let width = result.canvas_w as f32 * scale;
                let height = result.canvas_h as f32 * scale;
                let seams = compute_seams(&entries, gap_display);
                CanvasLayout {
                    entries,
                    seams,
                    width,
                    height,
                    gap_px,
                    gap_display,
                    scale,
                    view,
                    mode: project.mode,
                    frozen_frame: None,
                    frozen_content: None,
                }
            }
        }
    }

    /// 裁剪拖动期间钉住画布的两条边，拖动全程不变。
    ///
    /// 传进来的是按下那一刻算好的锚点（见 `FrameAnchor`），`top_padding`、
    /// `left_padding`、`origin`、`max_scroll` 都按它算，界面和坐标换算不会打架。
    pub fn freeze_frame(mut self, anchor: FrameAnchor) -> Self {
        self.frozen_frame = Some(anchor);
        self
    }

    /// 裁剪拖动期间撑住滚动内容尺寸，参数是两个方向的可滚动范围。
    ///
    /// 传进来的范围会换算成内容尺寸下限：内容宽不低于「视口宽 + 横向范围」，
    /// 内容高不低于「视口高 + 纵向范围」。这样即使作品被裁小了，滚动区也认为
    /// 内容还是原来那么大，偏移不会被夹，画面不会突然跳。
    pub fn freeze_scroll_extent(mut self, max_scroll: (f32, f32)) -> Self {
        self.frozen_content = Some(max_scroll);
        self
    }

    /// 需求 8：图块 `entry` 的这条裁剪边是不是紧贴着另一张图，只有这种边的
    /// 热区才需要往图内让出死区。
    ///
    /// 两条都要满足才算：
    /// 1. 间距为 0。间距大于 0 时两块图之间隔着可见缝隙，热区各自待在自己块里
    ///    根本不会重叠，留死区只会白缩小可抓范围；接缝的相邻判据带 0.75 容差，
    ///    间距大于 0 时照样会算出接缝，所以这一条不能省。
    /// 2. 这条边确实有紧贴的邻居。外沿（第一张的顶边、最后一张的底边、单张图
    ///    的四条边）没有歧义，不用缩影。
    ///
    /// 判据是接缝的中心线正好落在这条边上，而且接缝长条跟这条边有一段重叠
    /// （否则那条接缝属于同一水平线或竖直线上别的图块）。
    pub fn edge_touches_neighbour(&self, entry: &CanvasEntry, edge: ManualEdge) -> bool {
        if self.gap_px != 0 {
            return false;
        }
        let rect = entry.rect;
        let tol = 0.75;
        self.seams.iter().any(|seam| {
            let spans = match seam.axis {
                SeamAxis::Vertical => {
                    rect.right() > seam.rect.x + tol && seam.rect.right() > rect.x + tol
                }
                SeamAxis::Horizontal => {
                    rect.bottom() > seam.rect.y + tol && seam.rect.bottom() > rect.y + tol
                }
            };
            if !spans {
                return false;
            }
            match (seam.axis, edge) {
                // 上下相邻：接缝横着铺开，中心线落在上边或下边上。
                (SeamAxis::Vertical, ManualEdge::Top) => (rect.y - seam.center).abs() < tol,
                (SeamAxis::Vertical, ManualEdge::Bottom) => (rect.bottom() - seam.center).abs() < tol,
                // 左右相邻：接缝竖着铺开，中心线落在左边或右边上。
                (SeamAxis::Horizontal, ManualEdge::Left) => (rect.x - seam.center).abs() < tol,
                (SeamAxis::Horizontal, ManualEdge::Right) => (rect.right() - seam.center).abs() < tol,
                // 纵向的边配横向的接缝这类组合不可能出现，直接不算。
                _ => false,
            }
        })
    }

    /// 滚动区的内容尺寸下限，给渲染层撑住滚动范围和居中基准。
    ///
    /// 返回 `(内容宽下限, 内容高下限)`；没有冻结时都是 0，等于不设下限。
    pub fn scroll_content_floor(&self, viewport: Size<Pixels>) -> (f32, f32) {
        match self.frozen_content {
            Some((max_x, max_y)) => (
                f32::from(viewport.width) + max_x,
                f32::from(viewport.height) + max_y,
            ),
            None => (0.0, 0.0),
        }
    }

    pub fn top_padding(&self, viewport: Size<Pixels>) -> f32 {
        if let Some(frame) = self.frozen_frame {
            return frame.vertical.padding(self);
        }
        let pad = f32::from(space::XL);
        let height = f32::from(viewport.height);
        let centred = (height - self.height) / 2.0;
        let above_capsule = height - f32::from(tokens::size::CANVAS_BOTTOM_PAD) - self.height;
        centred.min(above_capsule).max(pad)
    }

    /// 作品左边在滚动内容里的位置。
    ///
    /// 平时按「作品宽 + 两侧留白」与窗口宽居中；拖动裁剪线时按锚点钉住左边或右边。
    pub fn left_padding(&self, viewport: Size<Pixels>) -> f32 {
        if let Some(frame) = self.frozen_frame {
            return frame.horizontal.padding(self);
        }
        let pad = f32::from(tokens::CANVAS_SIDE_PAD);
        ((self.width + 2.0 * pad).max(f32::from(viewport.width)) - self.width) / 2.0
    }

    /// 图块 id 的 edge 这条边在画布内容坐标里的位置。
    pub fn pinned_edge(&self, id: ItemId, edge: ManualEdge) -> Option<f32> {
        let entry = self.entry(id)?;
        Some(match edge {
            ManualEdge::Top => entry.rect.y,
            ManualEdge::Bottom => entry.rect.bottom(),
            ManualEdge::Left => entry.rect.x,
            ManualEdge::Right => entry.rect.right(),
        })
    }

    /// 裁剪拖动时留白吸收不了、要由滚动补的位移 (横向, 纵向)，负值表示往右下滚。
    pub fn frozen_scroll_extra(&self) -> (f32, f32) {
        match self.frozen_frame {
            Some(frame) => (
                frame.horizontal.overflow(self),
                frame.vertical.overflow(self),
            ),
            None => (0.0, 0.0),
        }
    }

    /// 滚动内容至少要多宽：作品 + 左边留白 + 右侧 `CANVAS_SIDE_PAD`。
    pub fn content_width(&self, viewport: Size<Pixels>) -> f32 {
        (self.left_padding(viewport) + self.width + f32::from(tokens::CANVAS_SIDE_PAD))
            .max(f32::from(viewport.width))
    }

    /// 作品左上角在窗口里的位置。
    ///
    /// scroll 是滚动条偏移（向右、向下滚动时为负）。作品在滚动内容里的位置由
    /// `left_padding` / `top_padding` 给出；拖动裁剪线时它们按锚点变化。
    pub fn origin(&self, viewport: Size<Pixels>, scroll: Point<Pixels>) -> Point<f32> {
        point(
            self.left_padding(viewport) + f32::from(scroll.x),
            self.top_padding(viewport) + f32::from(scroll.y),
        )
    }

    /// 这个排版在给定视口里最多能滚多远（正值，往左上滚）。
    ///
    /// 公式和 `origin` 一致：横向内容宽见 `content_width`，纵向内容高取
    /// 「上方留白 + 作品高 + 底部留白」。
    ///
    /// 不读 `ScrollHandle::max_offset()`：那是上一帧布局量出来的值，比例刚改完
    /// 那一帧读到的还是旧范围的数，按它夹紧会把滚动位置截在半路。
    pub fn max_scroll(&self, viewport: Size<Pixels>) -> (f32, f32) {
        let content_width = self.content_width(viewport);
        let content_height = self.top_padding(viewport)
            + self.height
            + f32::from(tokens::size::CANVAS_BOTTOM_PAD);
        let (max_x, max_y) = (
            (content_width - f32::from(viewport.width)).max(0.0),
            (content_height - f32::from(viewport.height)).max(0.0),
        );
        // 裁剪拖动期间不支持缩小的范围：渲染层按 `scroll_content_floor` 撑住
        // 内容尺寸，这里返回同一个下限，两边的滚动范围才一致。
        let (floor_x, floor_y) = self.frozen_content.unwrap_or((0.0, 0.0));
        (max_x.max(floor_x), max_y.max(floor_y))
    }

    /// 图块是横向排开（看横坐标）还是上下堆叠（看纵坐标）。
    ///
    /// 用图块整体跨度的宽高比判断：左右排开的宽大于高，上下堆叠的高大于宽。
    pub fn flows_horizontally(&self) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        let min_x = self
            .entries
            .iter()
            .map(|entry| entry.rect.x)
            .fold(f32::INFINITY, f32::min);
        let max_x = self
            .entries
            .iter()
            .map(|entry| entry.rect.right())
            .fold(f32::NEG_INFINITY, f32::max);
        let min_y = self
            .entries
            .iter()
            .map(|entry| entry.rect.y)
            .fold(f32::INFINITY, f32::min);
        let max_y = self
            .entries
            .iter()
            .map(|entry| entry.rect.bottom())
            .fold(f32::NEG_INFINITY, f32::max);
        (max_x - min_x) > (max_y - min_y)
    }

    /// 拖动排序时，指针落点对应的插入位置。
    ///
    /// 返回「该插到哪张图前面」，`None` 表示插到末尾。图块已按项目顺序排好；
    /// 判断方向看整体形状：上下堆叠的看纵坐标，左右排开的看横坐标，网格取跨度大的方向。
    pub fn insertion_target(&self, position: Point<f32>) -> Option<ItemId> {
        if self.entries.is_empty() {
            return None;
        }
        let horizontal = self.flows_horizontally();
        // 二维网格里把指针投影到主轴会把同一行/同一列的图都算错，
        // 所以指针落在某块图上时，按那块图自己的中线决定插到它前还是后。
        if let Some(entry) = self.entries.iter().find(|entry| entry.rect.contains(position)) {
            let center = if horizontal {
                entry.rect.x + entry.rect.w / 2.0
            } else {
                entry.rect.y + entry.rect.h / 2.0
            };
            let coord = if horizontal { position.x } else { position.y };
            if coord < center {
                return Some(entry.id);
            }
            let index = self
                .entries
                .iter()
                .position(|candidate| candidate.id == entry.id)?;
            return self.entries.get(index + 1).map(|next| next.id);
        }
        self.projected_insertion_target(position, horizontal)
    }

    /// 指针不在任何图块上时，沿主轴投影找插入位置；横向看 x，竖向看 y。
    fn projected_insertion_target(&self, position: Point<f32>, horizontal: bool) -> Option<ItemId> {
        for entry in &self.entries {
            let center = if horizontal {
                entry.rect.x + entry.rect.w / 2.0
            } else {
                entry.rect.y + entry.rect.h / 2.0
            };
            let coord = if horizontal { position.x } else { position.y };
            if coord < center {
                return Some(entry.id);
            }
        }
        None
    }

    /// 拖动排序时，指针落点对应的插入位置（指针一覆盖目标图就换序）。
    ///
    /// 用的是「被拖图以半透明占位留在临时顺序里」的排版（Placeholder），
    /// 和画面上看到的落点一致。`dragged_index` 是被拖图在这份临时排版里的下标：
    /// - 指针落在被拖图自己的占位上：沿相邻图的排列方向，没过占位中线就保持原位，
    ///   过了中线就往后挪一位（后面没图了就插到末尾）；
    /// - 指针落在另一张图上：若 `dragged_index < j`（占位在它前面，现在往下拖），
    ///   插到这张图后面；若 `dragged_index > j`（占位在它后面，现在往上拖），
    ///   插到这张图前面。
    ///
    /// 指针不在任何图上时沿用 `insertion_target` 的投影逻辑，拖到作品块外
    /// 松手仍能插到末尾。
    pub fn insertion_target_for_drag(
        &self,
        position: Point<f32>,
        dragged_index: usize,
    ) -> Option<ItemId> {
        if self.entries.is_empty() {
            return None;
        }
        if let Some((j, entry)) = self
            .entries
            .iter()
            .enumerate()
            .find(|(_, entry)| entry.rect.contains(position))
        {
            if j == dragged_index {
                // 还压在自己的占位上：按指针相对自己占位中心、沿相邻图的排列方向
                // 决定要不要往后挪。排版固定后若一律保持原位，小幅拖动就永远换不了序。
                let Some(next) = self.entries.get(j + 1) else {
                    // 自己是最后一张，保持原位。
                    return None;
                };
                let center_x = entry.rect.x + entry.rect.w * 0.5;
                let center_y = entry.rect.y + entry.rect.h * 0.5;
                let next_x = next.rect.x + next.rect.w * 0.5;
                let next_y = next.rect.y + next.rect.h * 0.5;
                // 下一张相对自己往哪个方向排，就沿哪个轴判断。宽扁的字幕带虽然整体
                // 看着是横向，两张图实际是上下堆叠，必须按 y 判断。
                let dx = (next_x - center_x).abs();
                let dy = (next_y - center_y).abs();
                let (start, size, coord) = if dy >= dx {
                    (entry.rect.y, entry.rect.h, position.y)
                } else {
                    (entry.rect.x, entry.rect.w, position.x)
                };
                if coord < start + size * 0.5 {
                    // 还没越过自己占位的中线，保持原位。
                    return Some(next.id);
                }
                // 越过中线：往后挪一位。后面没有图了就插到末尾。
                return match self.entries.get(j + 2) {
                    Some(entry) => Some(entry.id),
                    None => None,
                };
            }
            if j < dragged_index {
                // 占位在目标后面，往上拖：插到目标前面。
                return Some(entry.id);
            }
            // 占位在目标前面，往下拖：插到目标后面。
            return self.entries.get(j + 1).map(|next| next.id);
        }
        self.projected_insertion_target(position, self.flows_horizontally())
    }

    pub fn block_at(&self, position: Point<f32>) -> Option<ItemId> {
        self.entries
            .iter()
            .find(|entry| entry.rect.contains(position))
            .map(|entry| entry.id)
    }

    pub fn entry(&self, id: ItemId) -> Option<&CanvasEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    pub fn seam_at(&self, position: Point<f32>) -> Option<usize> {
        self.seams
            .iter()
            .find(|seam| seam.rect.contains(position))
            .map(|seam| seam.index)
    }

    /// 作品左侧那个缝隙与颜色控件占的矩形，用窗口坐标。
    ///
    /// 只有作品里至少有一条接缝时才画这个控件，所以没有接缝就返回 `None`。
    ///
    /// 需求 12：控件固定在「看得见的画布区域」的垂直中央，不再挂在作品上。
    /// 作品很高、需要滚动的时候，挂在作品上会让控件跟着滚出屏幕；固定在
    /// 视口中央才一直够得着。横向仍然贴着作品的左边缘。
    pub fn gap_control_rect(&self, viewport: Size<Pixels>, scroll: Point<Pixels>) -> Option<Rect> {
        if self.seams.is_empty() {
            return None;
        }
        let origin = self.origin(viewport, scroll);
        Some(gap_control_rect(
            f32::from(viewport.height),
            origin.x,
            f32::from(viewport.width),
        ))
    }
}

/// 作品左侧缝隙控件的矩形，用窗口坐标。
///
/// `viewport_height` 是画布可视区域的高度，控件在它中间垂直居中；
/// `artwork_x` 是作品左边缘的窗口横坐标，控件贴在它左边；
/// `viewport_width` 用来把控件夹进可视区域，窗口很窄时也看得见。
pub fn gap_control_rect(viewport_height: f32, artwork_x: f32, viewport_width: f32) -> Rect {
    let w = f32::from(tokens::GAP_CONTROL_W);
    let h = f32::from(tokens::GAP_CONTROL_H);
    let x = artwork_x - f32::from(tokens::GAP_CONTROL_GAP) - w;
    Rect::new(
        x.clamp(0.0, (viewport_width - w).max(0.0)),
        ((viewport_height - h) / 2.0).max(0.0),
        w,
        h,
    )
}

/// 算出所有相邻图块之间的接缝亮线。
///
/// 上下相邻的两张图给一条横向接缝，左右相邻的给一条竖向接缝。
/// 亮线以缝隙中线为中心，最宽 12 像素。
pub fn compute_seams(entries: &[CanvasEntry], gap_display: f32) -> Vec<Seam> {
    // 亮线以缝隙中线为中心，宽度不超过缝隙本身太多：
    // 没有缝隙时只剩交界处 8 像素。
    let half = (gap_display * 0.5).clamp(4.0, f32::from(SEAM_HOTZONE) / 2.0);

    // 只找「正好在下方 / 右方」的邻居：按量化后的 y、x 建索引，把 O(n²)
    // 的两两比较降到 O(n)。容差 0.75 小于一个桶，查相邻三个桶即可覆盖。
    let mut by_y: HashMap<i64, Vec<usize>> = HashMap::with_capacity(entries.len());
    let mut by_x: HashMap<i64, Vec<usize>> = HashMap::with_capacity(entries.len());
    for (i, entry) in entries.iter().enumerate() {
        by_y.entry(quantize(entry.rect.y)).or_default().push(i);
        by_x.entry(quantize(entry.rect.x)).or_default().push(i);
    }

    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let a = entry.rect;
        collect_candidates(&by_y, a.bottom() + gap_display, i, &mut pairs);
        collect_candidates(&by_x, a.right() + gap_display, i, &mut pairs);
    }
    // 排序去重后按 (i, j) 顺序生成，接缝编号与原两两遍历完全一致。
    pairs.sort_unstable();
    pairs.dedup();

    let mut seams = Vec::new();
    let mut index = 0;
    for (i, j) in pairs {
        let a = entries[i].rect;
        let b = entries[j].rect;
        let overlap_x = a.overlap_x(&b);
        let overlap_y = a.overlap_y(&b);
        // 上下相邻：a 在上，b 在下
        let vertical_gap = b.y - a.bottom();
        if overlap_x > 1.0 && (vertical_gap - gap_display).abs() < 0.75 {
            let center = a.bottom() + gap_display / 2.0;
            seams.push(Seam {
                index,
                rect: Rect::new(a.x.max(b.x), center - half, overlap_x, half * 2.0),
                axis: SeamAxis::Vertical,
                center,
            });
            index += 1;
        }
        // 左右相邻：a 在左，b 在右
        let horizontal_gap = b.x - a.right();
        if overlap_y > 1.0 && (horizontal_gap - gap_display).abs() < 0.75 {
            let center = a.right() + gap_display / 2.0;
            seams.push(Seam {
                index,
                rect: Rect::new(center - half, a.y.max(b.y), half * 2.0, overlap_y),
                axis: SeamAxis::Horizontal,
                center,
            });
            index += 1;
        }
    }
    seams
}

/// 按整数像素分桶，用于接缝邻居的常量时间定位。
fn quantize(value: f32) -> i64 {
    value.round() as i64
}

/// 收集可能在目标坐标这条轴线上的、下标大于 i 的邻居。
fn collect_candidates(
    by_axis: &HashMap<i64, Vec<usize>>,
    target: f32,
    i: usize,
    out: &mut Vec<(usize, usize)>,
) {
    let bucket = quantize(target);
    for key in [bucket - 1, bucket, bucket + 1] {
        if let Some(indices) = by_axis.get(&key) {
            for &j in indices {
                if j > i {
                    out.push((i, j));
                }
            }
        }
    }
}

/// 拉框多选：返回被这个矩形碰到的所有图块 id，顺序和画布上的顺序一致。
pub fn marquee_hits(rect: Rect, entries: &[(ItemId, Rect)]) -> Vec<ItemId> {
    entries
        .iter()
        .filter(|(_, block)| rect.intersects(block))
        .map(|(id, _)| *id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::px;

    fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect::new(x, y, w, h)
    }

    fn entry(id: ItemId, x: f32, y: f32, w: f32, h: f32) -> CanvasEntry {
        CanvasEntry {
            id,
            band: CropBand::rows(200, 0, 100),
            rect: rect(x, y, w, h),
            display_width: w,
            display_height: h,
            is_placeholder: false,
        }
    }

    /// 造一张参与排版的测试图。
    fn layout_item(id: ItemId, w: u32, h: u32) -> crate::model::Item {
        use crate::model::{AnalysisState, ItemStatus, SourceImage};
        crate::model::Item {
            id,
            name: format!("test-{id}"),
            width: w,
            height: h,
            source: SourceImage::Pixels(std::sync::Arc::new(
                image::RgbImage::from_pixel(w, h, image::Rgb([40, 40, 44])),
            )),
            block: None,
            raw_line_heights: None,
            status: ItemStatus::NoSubtitle,
            keep_whole: true,
            manual: None,
            analysis: AnalysisState::NotNeeded,
            fingerprint: Default::default(),
        }
    }

    /// 只带尺寸、不带像素的测试图：整幅适配只看画布尺寸，不用为几十 MB 的原图
    /// 分配内存。
    fn sized_item(id: ItemId, w: u32, h: u32) -> crate::model::Item {
        use crate::model::{AnalysisState, ItemStatus, SourceImage};
        crate::model::Item {
            id,
            name: format!("sized-{id}"),
            width: w,
            height: h,
            source: SourceImage::File(std::path::PathBuf::from("未解码.png")),
            block: None,
            raw_line_heights: None,
            status: ItemStatus::NoSubtitle,
            keep_whole: true,
            manual: None,
            analysis: AnalysisState::NotNeeded,
            fingerprint: Default::default(),
        }
    }

    fn window_1381x804() -> Size<Pixels> {
        Size {
            width: px(1381.),
            height: px(804.),
        }
    }

    /// 1381×804 窗口的可用区域是宽 1285、高 684。整幅适配比例独立按
    /// 「可用宽 ÷ 成品宽、可用高 ÷ 成品高取更小」算，不借产品函数。
    fn expected_fit_scale(canvas_w: f32, canvas_h: f32) -> f32 {
        (1285.0 / canvas_w).min(684.0 / canvas_h).min(1.0)
    }

    /// 缩放后整幅成品应该落在可用区域里；比例小于 100% 时至少有一条边贴住可用区域。
    fn assert_whole_canvas_fits(layout: &CanvasLayout) {
        assert!(
            layout.width <= 1285.0 + 1e-3,
            "成品宽超出可用宽：{}",
            layout.width
        );
        assert!(
            layout.height <= 684.0 + 1e-3,
            "成品高超出可用高：{}",
            layout.height
        );
        assert!(
            (layout.width - 1285.0).abs() < 1e-3 || (layout.height - 684.0).abs() < 1e-3,
            "比例小于 100% 时整幅应贴住可用区域的一条边：{}×{}",
            layout.width,
            layout.height
        );
    }

    /// 字幕模式按整幅成品画布适配：1920×1080 的单图在 1381×804 的窗口里
    /// 缩到约 0.633，整幅高度正好贴住可用高 684。
    #[test]
    fn subtitle_fit_uses_the_whole_canvas() {
        let mut project = Project::default();
        project.mode = Mode::Subtitle;
        project.items = vec![sized_item(1, 1920, 1080)];
        let layout = CanvasLayout::new(
            &project,
            tokens::ViewScale::fit(),
            DragPreview::None,
            window_1381x804(),
        );
        let expected = 684.0 / 1080.0;
        assert!(
            (layout.scale - expected).abs() < 1e-6,
            "实际 {}",
            layout.scale
        );
        assert!(
            (layout.scale - 0.633_333_3).abs() < 1e-4,
            "应约等于 0.633，实际 {}",
            layout.scale
        );
        assert!((layout.width - 1920.0 * expected).abs() < 1e-3);
        assert!(
            (layout.height - 684.0).abs() < 1e-3,
            "整幅画布应贴住可用高，实际 {}",
            layout.height
        );
        assert!(layout.width <= 1285.0 + 1e-3, "宽度不能超出可用宽");
    }

    /// 字幕模式和排版模式走同一条规则：同一张图在两种模式下比例、成品尺寸都一样。
    #[test]
    fn layout_and_subtitle_fit_use_the_same_rule() {
        let viewport = window_1381x804();
        let mut subtitle = Project::default();
        subtitle.mode = Mode::Subtitle;
        subtitle.items = vec![sized_item(1, 1920, 1080)];
        let mut arranged = Project::default();
        arranged.mode = Mode::Layout;
        arranged.settings.layout = crate::model::LayoutTarget::Row;
        arranged.items = vec![sized_item(1, 1920, 1080)];
        let by_subtitle = CanvasLayout::new(
            &subtitle,
            tokens::ViewScale::fit(),
            DragPreview::None,
            viewport,
        );
        let by_layout = CanvasLayout::new(
            &arranged,
            tokens::ViewScale::fit(),
            DragPreview::None,
            viewport,
        );
        assert!(
            (by_subtitle.scale - by_layout.scale).abs() < 1e-6,
            "字幕模式 {} 对排版模式 {}",
            by_subtitle.scale,
            by_layout.scale
        );
        assert!((by_subtitle.width - by_layout.width).abs() < 1e-3);
        assert!((by_subtitle.height - by_layout.height).abs() < 1e-3);
    }

    /// 小图按原尺寸显示，不放大。
    #[test]
    fn small_canvas_is_not_enlarged() {
        let mut project = Project::default();
        project.items = vec![sized_item(1, 200, 100)];
        for mode in [Mode::Subtitle, Mode::Layout] {
            project.mode = mode;
            let layout = CanvasLayout::new(
                &project,
                tokens::ViewScale::fit(),
                DragPreview::None,
                window_1381x804(),
            );
            assert_eq!(layout.scale, 1.0, "{mode:?} 下 200×100 的小图不该放大");
            assert!((layout.width - 200.0).abs() < 1e-3);
            assert!((layout.height - 100.0).abs() < 1e-3);
        }
    }

    /// 很高的成品要缩到 5% 以下：3840×21600 在 1381×804 的窗口里约 0.03167。
    #[test]
    fn tall_canvas_shrinks_below_five_percent() {
        let mut project = Project::default();
        project.mode = Mode::Layout;
        project.settings.layout = crate::model::LayoutTarget::Column;
        project.items = vec![sized_item(1, 3840, 21600)];
        let layout = CanvasLayout::new(
            &project,
            tokens::ViewScale::fit(),
            DragPreview::None,
            window_1381x804(),
        );
        let expected = 684.0 / 21600.0;
        assert!(
            (layout.scale - expected).abs() < 1e-6,
            "实际 {}",
            layout.scale
        );
        assert!(
            (layout.scale - 0.031_666_7).abs() < 1e-4,
            "应约等于 0.03167，实际 {}",
            layout.scale
        );
        assert!(layout.scale < 0.05, "允许缩到 5% 以下");
        assert!((layout.height - 684.0).abs() < 0.01);
    }

    /// 字幕模式的成品画布高度要算上图和图的缝隙，缝隙也跟着一起缩放。
    #[test]
    fn subtitle_canvas_height_counts_the_gap() {
        let mut project = Project::default();
        project.mode = Mode::Subtitle;
        project.settings.gap = project.settings.gap.with_px(100);
        project.items = vec![sized_item(1, 1000, 500), sized_item(2, 1000, 500)];
        let layout = CanvasLayout::new(
            &project,
            tokens::ViewScale::fit(),
            DragPreview::None,
            window_1381x804(),
        );
        // 成品画布 1000×(500 + 100 + 500) = 1000×1100，高度 684 这条更紧。
        let expected = 684.0 / 1100.0;
        assert!(
            (layout.scale - expected).abs() < 1e-6,
            "实际 {}",
            layout.scale
        );
        assert!(
            (layout.height - 684.0).abs() < 1e-3,
            "实际 {}",
            layout.height
        );
        assert!((layout.gap_display - 100.0 * expected).abs() < 1e-3);
        assert_eq!(layout.entries.len(), 2);
    }

    /// 循环排版（Shuffle）也按铺满后的整幅成品画布适配，不再有单独的基准。
    #[test]
    fn shuffle_fit_uses_the_whole_stitched_canvas() {
        use crate::model::LayoutTarget;

        let mut project = Project::default();
        project.mode = Mode::Layout;
        // shuffle(0) 是列版式 [[第1张], [第2、3张]]，两列等高铺满。
        project.settings.layout = LayoutTarget::Shuffle(0);
        project.items = vec![
            sized_item(1, 2000, 1000),
            sized_item(2, 1000, 2000),
            sized_item(3, 1000, 1000),
        ];
        let layout = CanvasLayout::new(
            &project,
            tokens::ViewScale::fit(),
            DragPreview::None,
            window_1381x804(),
        );

        // 铺满后成品画布：两列拉成同高 3000，宽度 6000 + 1000 = 7000。
        let sizes = [(2000, 1000), (1000, 2000), (1000, 1000)];
        let arranged = layout::arrange(&sizes, LayoutTarget::Shuffle(0), 0);
        assert_eq!(
            (arranged.canvas_w, arranged.canvas_h),
            (7000, 3000),
            "循环排版铺满后的成品画布"
        );
        let expected = expected_fit_scale(7000.0, 3000.0);
        assert!(
            (layout.scale - expected).abs() < 1e-6,
            "循环排版应按整幅 7000×3000 适配，期望 {expected}，实际 {}",
            layout.scale
        );
        assert!(layout.scale < 1.0, "铺满后的画布比可用区域大，要缩小");
        assert!((layout.width - 1285.0).abs() < 1e-3);
        assert_whole_canvas_fits(&layout);
        // 每个图块都在整幅画布范围内，缩放不会让某一张单独越界。
        for entry in &layout.entries {
            assert!(entry.rect.right() <= layout.width + 1e-3);
            assert!(entry.rect.bottom() <= layout.height + 1e-3);
        }
    }

    /// 固定比例排版（Aspect）同样按排版后的整幅成品画布适配。
    #[test]
    fn aspect_fit_uses_the_whole_stitched_canvas() {
        use crate::model::LayoutTarget;

        let mut project = Project::default();
        project.mode = Mode::Layout;
        project.settings.layout = LayoutTarget::Aspect(1.0);
        project.items = vec![
            sized_item(1, 2000, 1000),
            sized_item(2, 2000, 1000),
            sized_item(3, 1000, 2000),
            sized_item(4, 1000, 2000),
        ];
        let layout = CanvasLayout::new(
            &project,
            tokens::ViewScale::fit(),
            DragPreview::None,
            window_1381x804(),
        );

        // 成品画布尺寸由排版算出；比例按可用区域独立算，不借产品函数。
        let sizes = [(2000, 1000), (2000, 1000), (1000, 2000), (1000, 2000)];
        let arranged = layout::arrange(&sizes, LayoutTarget::Aspect(1.0), 0);
        assert!(
            arranged.canvas_w > 0 && arranged.canvas_h > 0,
            "固定比例排版应得到有效画布"
        );
        let expected = expected_fit_scale(arranged.canvas_w as f32, arranged.canvas_h as f32);
        assert!(
            (layout.scale - expected).abs() < 1e-6,
            "固定比例排版应按整幅 {0}×{1} 适配，期望 {expected}，实际 {2}",
            arranged.canvas_w,
            arranged.canvas_h,
            layout.scale
        );
        assert!(layout.scale < 1.0, "成品画布比可用区域大，要缩小");
        assert_whole_canvas_fits(&layout);
        for entry in &layout.entries {
            assert!(entry.rect.right() <= layout.width + 1e-3);
            assert!(entry.rect.bottom() <= layout.height + 1e-3);
        }
    }

    /// 造一个「尺寸已经知道，但一张都还画不出来」的作品：图还在识别中。
    fn all_pending_project() -> Project {
        let mut project = Project::default();
        let mut item = sized_item(1, 1920, 1080);
        item.status = crate::model::ItemStatus::Pending;
        item.analysis = crate::model::AnalysisState::PendingAnalysis;
        item.keep_whole = false;
        project.items = vec![item];
        project
    }

    /// 空作品、全部还在识别中：没有画布可适配，自动适应按 100%。
    #[test]
    fn empty_canvas_stays_at_one_hundred_percent_in_fit() {
        for pending in [false, true] {
            for mode in [Mode::Subtitle, Mode::Layout] {
                let mut project = if pending {
                    all_pending_project()
                } else {
                    Project::default()
                };
                project.mode = mode;
                let layout = CanvasLayout::new(
                    &project,
                    tokens::ViewScale::fit(),
                    DragPreview::None,
                    window_1381x804(),
                );
                assert!(layout.entries.is_empty());
                assert_eq!(
                    layout.scale, 1.0,
                    "{mode:?} 下 pending={pending} 没有图块，自动适应按 100%"
                );
            }
        }
    }

    /// 空作品、全部还在识别中：手动比例不能被写死成 100%，否则缩放胶囊的读数
    /// 和「1:1」高亮会跟真实比例对不上。
    #[test]
    fn empty_canvas_keeps_the_manual_scale() {
        for pending in [false, true] {
            for mode in [Mode::Subtitle, Mode::Layout] {
                let mut project = if pending {
                    all_pending_project()
                } else {
                    Project::default()
                };
                project.mode = mode;
                let layout = CanvasLayout::new(
                    &project,
                    tokens::ViewScale::manual(1.1),
                    DragPreview::None,
                    window_1381x804(),
                );
                assert!(layout.entries.is_empty());
                assert!(
                    (layout.scale - 1.1).abs() < 1e-6,
                    "{mode:?} 下 pending={pending} 应保留手动比例，实际 {}",
                    layout.scale
                );
                // 没有画布就没有显示尺寸：比例是读数，不该凭空造出画布。
                assert_eq!(layout.width, 0.0);
                assert_eq!(layout.height, 0.0);
            }
        }
    }

    /// 整列交换的预览：Swapped 必须把顺序和版式都换成松手后的样子，
    /// 让图块位置在松手前后保持一致。
    #[test]
    fn swapped_preview_places_the_dragged_image_in_the_target_column() {
        use crate::model::LayoutTarget;

        // 原始顺序 [1, 3, 9]，shuffle(1) 列版式切成 [[0,1], [2]]：图9 独占右列。
        let mut project = Project::default();
        project.mode = Mode::Layout;
        project.settings.layout = LayoutTarget::Shuffle(1);
        project.items = vec![
            layout_item(1, 1996, 2036),
            layout_item(3, 1996, 2036),
            layout_item(9, 3840, 4495),
        ];

        let viewport = Size {
            width: px(1200.),
            height: px(3000.),
        };
        // 松手后的结果：顺序 [9,1,3]，版式切成 [[0], [1,2]]，图9 独占左列。
        let swapped = DragPreview::Swapped {
            id: 9,
            order: vec![9, 1, 3],
            layout: LayoutTarget::Shuffle(0),
        };
        let layout = CanvasLayout::new(&project, tokens::ViewScale::fit(), swapped, viewport);

        let nine_x = layout.entry(9).expect("图9应在预览里").rect.x;
        let one_x = layout.entry(1).expect("图1应在预览里").rect.x;
        let three_x = layout.entry(3).expect("图3应在预览里").rect.x;
        assert!(
            nine_x < one_x && nine_x < three_x,
            "交换预览里图9应在左列：图9={nine_x} 图1={one_x} 图3={three_x}"
        );
        assert!(
            (one_x - three_x).abs() < 1e-3,
            "图1和图3应在右列同一列：图1={one_x} 图3={three_x}"
        );
    }

    #[test]
    fn marquee_selects_every_block_it_touches() {
        let blocks = vec![
            (1, rect(0.0, 0.0, 100.0, 100.0)),
            (2, rect(0.0, 100.0, 100.0, 100.0)),
            (3, rect(0.0, 200.0, 100.0, 100.0)),
        ];
        // 只盖住第一张的下半和第二张的上半
        let hits = marquee_hits(rect(-10.0, 50.0, 120.0, 100.0), &blocks);
        assert_eq!(hits, vec![1, 2]);

        // 从下往上拉，矩形交换角点之后还能正确选中
        let drag = Rect::from_corners(point(110.0, 320.0), point(-10.0, 180.0));
        let hits = marquee_hits(drag, &blocks);
        assert_eq!(hits, vec![2, 3], "从下往上拉也要选中碰到的图");
    }

    #[test]
    fn marquee_ignores_blocks_outside_the_box() {
        let blocks = vec![(1, rect(0.0, 0.0, 100.0, 100.0))];
        assert!(marquee_hits(rect(200.0, 200.0, 50.0, 50.0), &blocks).is_empty());
        // 只碰到边不算碰到
        assert!(marquee_hits(rect(100.0, 0.0, 50.0, 100.0), &blocks).is_empty());
    }

    #[test]
    fn rect_normalizes_from_any_corner() {
        let a = Rect::from_corners(point(10.0, 20.0), point(30.0, 40.0));
        let b = Rect::from_corners(point(30.0, 40.0), point(10.0, 20.0));
        assert_eq!(a, b);
        assert_eq!(a, rect(10.0, 20.0, 20.0, 20.0));
    }

    /// 需求 8：只有「间距为 0 + 这条边真有紧贴的邻居」才留死区。
    #[test]
    fn seam_deadzone_only_applies_to_edges_touching_a_neighbour() {
        let layout = |gap_px: u32, entries: Vec<CanvasEntry>| {
            // 接缝按真实的显示间距算：间距大于 0 时接缝中心落在两块图之间。
            let gap_display = gap_px as f32;
            let seams = compute_seams(&entries, gap_display);
            CanvasLayout {
                entries,
                seams,
                width: 100.0,
                height: 200.0,
                gap_px,
                gap_display,
                scale: 1.0,
                view: tokens::ViewScale::fit(),
                mode: Mode::Subtitle,
                frozen_frame: None,
                frozen_content: None,
            }
        };
        // 上下紧贴：第一张的底边和第二张的顶边都挨着接缝。
        let stacked = layout(
            0,
            vec![entry(1, 0.0, 0.0, 100.0, 100.0), entry(2, 0.0, 100.0, 100.0, 100.0)],
        );
        let first = stacked.entries[0];
        let second = stacked.entries[1];
        assert!(stacked.edge_touches_neighbour(&first, ManualEdge::Bottom));
        assert!(stacked.edge_touches_neighbour(&second, ManualEdge::Top));
        // 外沿没有邻居，不留死区。
        assert!(!stacked.edge_touches_neighbour(&first, ManualEdge::Top));
        assert!(!stacked.edge_touches_neighbour(&second, ManualEdge::Bottom));
        assert!(!stacked.edge_touches_neighbour(&first, ManualEdge::Left));

        // 左右紧贴：第一张的右边和第二张的左边都挨着接缝。
        let side_by_side = layout(
            0,
            vec![entry(1, 0.0, 0.0, 100.0, 80.0), entry(2, 100.0, 0.0, 100.0, 80.0)],
        );
        let left = side_by_side.entries[0];
        let right = side_by_side.entries[1];
        assert!(side_by_side.edge_touches_neighbour(&left, ManualEdge::Right));
        assert!(side_by_side.edge_touches_neighbour(&right, ManualEdge::Left));
        assert!(!side_by_side.edge_touches_neighbour(&left, ManualEdge::Left));

        // 间距大于 0：接缝照样算得出来，但不能留死区。
        let spaced = layout(
            8,
            vec![entry(1, 0.0, 0.0, 100.0, 100.0), entry(2, 0.0, 108.0, 100.0, 100.0)],
        );
        assert!(
            !spaced.seams.is_empty(),
            "间距大于 0 时接缝仍然存在，所以 gap_px 这一条不能省"
        );
        assert!(!spaced.edge_touches_neighbour(&spaced.entries[0], ManualEdge::Bottom));
    }

    #[test]
    fn seams_appear_between_stacked_blocks() {
        let entries = vec![
            entry(1, 0.0, 0.0, 100.0, 100.0),
            entry(2, 0.0, 108.0, 100.0, 100.0),
        ];
        let seams = compute_seams(&entries, 8.0);
        assert_eq!(seams.len(), 1);
        let seam = seams[0];
        assert_eq!(seam.axis, SeamAxis::Vertical);
        // 接缝中心在 104；缝隙 8 像素时热区正好盖住缝隙：100..108
        assert!((seam.center - 104.0).abs() < 1e-3);
        assert!((seam.rect.y - 100.0).abs() < 1e-3);
        assert!((seam.rect.h - 8.0).abs() < 1e-3);
    }

    #[test]
    fn seams_ignore_blocks_that_are_not_adjacent() {
        let entries = vec![
            entry(1, 0.0, 0.0, 100.0, 100.0),
            entry(2, 0.0, 130.0, 100.0, 100.0),
        ];
        assert!(compute_seams(&entries, 8.0).is_empty(), "离得远就不算接缝");
    }

    #[test]
    fn seams_appear_between_side_by_side_blocks() {
        let entries = vec![
            entry(1, 0.0, 0.0, 100.0, 100.0),
            entry(2, 108.0, 0.0, 100.0, 100.0),
        ];
        let seams = compute_seams(&entries, 8.0);
        assert_eq!(seams.len(), 1);
        assert_eq!(seams[0].axis, SeamAxis::Horizontal);
        assert!((seams[0].center - 104.0).abs() < 1e-3);
    }

    #[test]
    fn origin_follows_both_scroll_axes() {
        let layout = CanvasLayout {
            entries: Vec::new(),
            seams: Vec::new(),
            width: 860.0,
            height: 400.0,
            gap_px: 0,
            gap_display: 0.0,
            scale: 1.0,
            view: tokens::ViewScale::fit(),
            mode: Mode::Layout,
            frozen_frame: None,
            frozen_content: None,
        };
        // 窗口比作品宽：作品左右居中
        let origin = layout.origin(
            Size {
                width: px(1240.),
                height: px(800.),
            },
            point(px(0.), px(0.)),
        );
        assert!((origin.x - 190.0).abs() < 1e-3);
        // 纵向同样居中：窗口高 800，作品高 400，上留白 (800-400)/2
        assert!((origin.y - 200.0).abs() < 1e-3);

        // 作品比窗口宽：靠横向滚动看，滚动偏移两个轴都要跟着走
        let origin = layout.origin(
            Size {
                width: px(400.),
                height: px(800.),
            },
            point(px(-100.), px(-40.)),
        );
        assert!((origin.x - (48.0 - 100.0)).abs() < 1e-3);
        assert!((origin.y - (200.0 - 40.0)).abs() < 1e-3);
    }

    #[test]
    fn origin_keeps_minimum_padding_when_artwork_is_taller_than_viewport() {
        let layout = CanvasLayout {
            entries: Vec::new(),
            seams: Vec::new(),
            width: 860.0,
            height: 1720.0,
            gap_px: 0,
            gap_display: 0.0,
            scale: 1.0,
            view: tokens::ViewScale::fit(),
            mode: Mode::Layout,
            frozen_frame: None,
            frozen_content: None,
        };
        // 作品比可视高度高：不留负留白，维持最小留白，靠纵向滚动看全。
        let origin = layout.origin(
            Size {
                width: px(1920.),
                height: px(1080.),
            },
            point(px(0.), px(0.)),
        );
        assert!((origin.y - 24.0).abs() < 1e-3);
    }

    /// 滚动范围按同一份排版算，不依赖上一帧量出来的值。
    #[test]
    fn max_scroll_matches_the_rendered_content_box() {
        let layout = CanvasLayout {
            entries: Vec::new(),
            seams: Vec::new(),
            width: 4000.0,
            height: 3000.0,
            gap_px: 0,
            gap_display: 0.0,
            scale: 1.0,
            view: tokens::ViewScale::manual(1.0),
            mode: Mode::Layout,
            frozen_frame: None,
            frozen_content: None,
        };
        let viewport = Size {
            width: px(1280.),
            height: px(860.),
        };
        let (max_x, max_y) = layout.max_scroll(viewport);
        assert!((max_x - (4000.0 + 96.0 - 1280.0)).abs() < 1e-3, "横向：{max_x}");
        assert!(max_y > 0.0, "纵向内容比窗口高，应能滚动：{max_y}");
        // 作品比窗口小时两个方向都滚不动。
        let small = CanvasLayout { width: 400.0, height: 300.0, ..layout };
        assert_eq!(small.max_scroll(viewport), (0.0, 0.0));
    }

    #[test]
    fn narrow_image_is_centered_on_its_narrow_axis() {
        // 10×10000 的窄图在竖排下：宽度 10 远小于窗口，横向必须居中。
        let layout = CanvasLayout {
            entries: Vec::new(),
            seams: Vec::new(),
            width: 10.0,
            height: 860.0,
            gap_px: 0,
            gap_display: 0.0,
            scale: 1.0,
            view: tokens::ViewScale::fit(),
            mode: Mode::Layout,
            frozen_frame: None,
            frozen_content: None,
        };
        let viewport = Size {
            width: px(1920.),
            height: px(1080.),
        };
        let origin = layout.origin(viewport, point(px(0.), px(0.)));
        assert!((origin.x - (1920.0 - 10.0) / 2.0).abs() < 1e-3);
    }

    fn layout_of(entries: Vec<CanvasEntry>) -> CanvasLayout {
        CanvasLayout {
            entries,
            seams: Vec::new(),
            width: 0.0,
            height: 0.0,
            gap_px: 0,
            gap_display: 0.0,
            scale: 1.0,
            view: tokens::ViewScale::fit(),
            mode: Mode::Subtitle,
            frozen_frame: None,
            frozen_content: None,
        }
    }

    #[test]
    fn compute_seams_has_no_duplicates_on_a_long_stack() {
        // 50 张纵向相邻的图块：接缝数等于相邻对数，编号也不重复。
        let entries: Vec<CanvasEntry> = (0..50)
            .map(|index| {
                entry(
                    index as ItemId + 1,
                    0.0,
                    index as f32 * 100.0,
                    100.0,
                    100.0,
                )
            })
            .collect();
        let seams = compute_seams(&entries, 0.0);
        assert_eq!(seams.len(), 49, "50 张竖排应有 49 条接缝");
        let mut indexes: Vec<usize> = seams.iter().map(|seam| seam.index).collect();
        indexes.sort_unstable();
        indexes.dedup();
        assert_eq!(indexes.len(), 49, "接缝编号不能重复");
    }

    #[test]
    fn insertion_target_reads_the_vertical_stack_by_y() {
        // 上下堆叠：指针在上半段插入到第一张前，中段插入到第二张前，越过全部就插到末尾。
        let layout = layout_of(vec![
            entry(1, 0.0, 0.0, 100.0, 100.0),
            entry(2, 0.0, 100.0, 100.0, 100.0),
        ]);
        assert_eq!(layout.insertion_target(point(50.0, 40.0)), Some(1));
        assert_eq!(layout.insertion_target(point(50.0, 140.0)), Some(2));
        assert_eq!(layout.insertion_target(point(50.0, 260.0)), None);
    }

    #[test]
    fn auto_scroll_pushes_away_from_the_edge_near_the_pointer() {
        let viewport: Size<f32> = gpui::size(1000.0, 800.0);
        // 视口中间不滚。
        assert_eq!(
            auto_scroll_intensity(point(500.0, 400.0), viewport, 96.0),
            (0.0, 0.0)
        );
        // 贴顶、贴左：内容往右下推，强度接近满格。
        let (x, y) = auto_scroll_intensity(point(10.0, 10.0), viewport, 96.0);
        assert!(x > 0.8 && y > 0.8, "左上角应接近满速：{x} {y}");
        // 贴底、贴右：内容往左上推。
        let (x, y) = auto_scroll_intensity(point(990.0, 790.0), viewport, 96.0);
        assert!(x < -0.8 && y < -0.8, "右下角应接近满速：{x} {y}");
        // 正好踩在边缘带的边界上时不滚。
        assert_eq!(
            auto_scroll_intensity(point(96.0, 704.0), viewport, 96.0),
            (0.0, 0.0)
        );
        // 指针跑到视口外，按满速推着走。
        assert_eq!(
            auto_scroll_intensity(point(-50.0, 900.0), viewport, 96.0),
            (1.0, -1.0)
        );
    }

    #[test]
    fn insertion_target_follows_the_block_under_the_pointer_in_a_grid() {
        // 2×2 网格：只看整体纵向投影的话，第二行右半边会被算成「最后面」。
        let layout = layout_of(vec![
            entry(1, 0.0, 0.0, 100.0, 100.0),
            entry(2, 100.0, 0.0, 100.0, 100.0),
            entry(3, 0.0, 100.0, 100.0, 100.0),
            entry(4, 100.0, 100.0, 100.0, 100.0),
        ]);
        assert_eq!(layout.insertion_target(point(40.0, 130.0)), Some(3));
        assert_eq!(
            layout.insertion_target(point(40.0, 170.0)),
            Some(4),
            "指针在第三张下半，应该插到第四张前"
        );
        assert_eq!(layout.insertion_target(point(160.0, 170.0)), None);
    }

    #[test]
    fn insertion_target_reads_a_row_by_x() {
        // 左右排开：按横坐标判断，越过最后一张就插到末尾。
        let layout = layout_of(vec![
            entry(1, 0.0, 0.0, 100.0, 100.0),
            entry(2, 100.0, 0.0, 100.0, 100.0),
        ]);
        assert_eq!(layout.insertion_target(point(40.0, 50.0)), Some(1));
        assert_eq!(layout.insertion_target(point(140.0, 50.0)), Some(2));
        assert_eq!(layout.insertion_target(point(260.0, 50.0)), None);
    }

    #[test]
    fn drag_target_inserts_after_the_covered_tile_when_moving_down() {
        // 占位在第 0 位（下标 0），指针落到它后面那张的上半段，就该插到那张后面。
        let layout = layout_of(vec![
            entry(1, 0.0, 0.0, 100.0, 100.0),
            entry(2, 0.0, 100.0, 100.0, 100.0),
            entry(3, 0.0, 200.0, 100.0, 100.0),
        ]);
        assert_eq!(
            layout.insertion_target_for_drag(point(50.0, 110.0), 0),
            Some(3)
        );
        assert_eq!(
            layout.insertion_target_for_drag(point(50.0, 10.0), 0),
            Some(2),
            "压在自己占位的上半就保持原位"
        );
        assert_eq!(
            layout.insertion_target_for_drag(point(50.0, 80.0), 0),
            Some(3),
            "压在自己占位下半、已经越过中线，就往后挪一位"
        );
        let row = layout_of(vec![
            entry(1, 0.0, 0.0, 100.0, 50.0),
            entry(2, 100.0, 0.0, 100.0, 50.0),
            entry(3, 200.0, 0.0, 100.0, 50.0),
        ]);
        assert_eq!(
            row.insertion_target_for_drag(point(110.0, 25.0), 0),
            Some(3)
        );
    }

    #[test]
    fn drag_target_inserts_before_the_covered_tile_when_moving_up() {
        // 占位在末尾（下标 2），往上拖覆盖第二张就插到它前面。
        let layout = layout_of(vec![
            entry(1, 0.0, 0.0, 100.0, 100.0),
            entry(2, 0.0, 100.0, 100.0, 100.0),
            entry(3, 0.0, 200.0, 100.0, 100.0),
        ]);
        assert_eq!(
            layout.insertion_target_for_drag(point(50.0, 150.0), 2),
            Some(2)
        );
        assert_eq!(
            layout.insertion_target_for_drag(point(50.0, 20.0), 2),
            Some(1)
        );
    }

    #[test]
    fn drag_target_covering_the_last_tile_moves_to_the_end() {
        let layout = layout_of(vec![
            entry(1, 0.0, 0.0, 100.0, 100.0),
            entry(2, 0.0, 100.0, 100.0, 100.0),
        ]);
        assert_eq!(
            layout.insertion_target_for_drag(point(50.0, 150.0), 0),
            None
        );
    }

    #[test]
    fn drag_target_outside_tiles_uses_the_same_projection() {
        let stack = layout_of(vec![
            entry(1, 0.0, 0.0, 100.0, 100.0),
            entry(2, 0.0, 100.0, 100.0, 100.0),
        ]);
        assert_eq!(
            stack.insertion_target_for_drag(point(-10.0, 10.0), 0),
            Some(1)
        );
        assert_eq!(
            stack.insertion_target_for_drag(point(150.0, 260.0), 0),
            None
        );
        assert_eq!(
            stack.insertion_target_for_drag(point(150.0, 120.0), 0),
            Some(2)
        );
        let row = layout_of(vec![
            entry(1, 0.0, 0.0, 100.0, 50.0),
            entry(2, 100.0, 0.0, 100.0, 50.0),
        ]);
        assert_eq!(row.insertion_target_for_drag(point(260.0, 25.0), 0), None);
        let grid = layout_of(vec![
            entry(1, 0.0, 0.0, 100.0, 100.0),
            entry(2, 100.0, 0.0, 100.0, 100.0),
            entry(3, 0.0, 100.0, 100.0, 100.0),
            entry(4, 100.0, 100.0, 100.0, 100.0),
        ]);
        assert_eq!(grid.insertion_target_for_drag(point(160.0, 210.0), 0), None);
    }

    /// 按图块算出接缝，拼一份带接缝的排版。
    fn artwork_with_seams(entries: Vec<CanvasEntry>, width: f32, height: f32) -> CanvasLayout {
        let seams = compute_seams(&entries, 0.0);
        CanvasLayout {
            entries,
            seams,
            width,
            height,
            gap_px: 0,
            gap_display: 0.0,
            scale: 1.0,
            view: tokens::ViewScale::fit(),
            mode: Mode::Subtitle,
            frozen_frame: None,
            frozen_content: None,
        }
    }

    /// 需求 12：控件贴在作品左边缘外，纵向在可视区域的正中央。
    #[test]
    fn gap_control_sits_left_of_the_artwork_and_is_centred_in_the_viewport() {
        let layout = artwork_with_seams(
            vec![
                entry(1, 0.0, 0.0, 100.0, 100.0),
                entry(2, 0.0, 100.0, 100.0, 100.0),
            ],
            100.0,
            200.0,
        );
        let viewport = Size {
            width: px(800.),
            height: px(600.),
        };
        let control = layout
            .gap_control_rect(viewport, point(px(0.), px(0.)))
            .expect("有接缝就该有控件");
        // 作品宽 100、视口宽 800：作品左边缘在 (800-100)/2 = 350。
        let artwork_left = 350.0;
        assert!(
            (control.right() - (artwork_left - 8.0)).abs() < 1e-3,
            "控件右边缘离作品左边缘 8 像素：{control:?}"
        );
        assert!(
            (control.y + control.h / 2.0 - 300.0).abs() < 1e-3,
            "控件纵向应在可视区域正中央：{control:?}"
        );
    }

    /// 需求 12：作品很高、滚动到底时，控件仍留在可视区域中央。
    #[test]
    fn gap_control_stays_centred_while_the_artwork_scrolls() {
        let layout = artwork_with_seams(
            vec![
                entry(1, 0.0, 0.0, 100.0, 1000.0),
                entry(2, 0.0, 1000.0, 100.0, 1000.0),
            ],
            100.0,
            2000.0,
        );
        let viewport = Size {
            width: px(800.),
            height: px(600.),
        };
        let top = layout
            .gap_control_rect(viewport, point(px(0.), px(0.)))
            .expect("有接缝就该有控件");
        let scrolled = layout
            .gap_control_rect(viewport, point(px(0.), px(-900.)))
            .expect("有接缝就该有控件");
        assert!(
            (top.y - scrolled.y).abs() < 1e-6,
            "滚动不该让控件跟着走：{top:?} -> {scrolled:?}"
        );
        assert!(
            (scrolled.y + scrolled.h / 2.0 - 300.0).abs() < 1e-3,
            "滚动后控件仍在可视区域中央：{scrolled:?}"
        );
    }

    #[test]
    fn gap_control_is_absent_with_fewer_than_two_images() {
        let layout = layout_of(vec![entry(1, 0.0, 0.0, 100.0, 100.0)]);
        assert!(layout.seams.is_empty(), "单张图没有接缝");
        let viewport = Size {
            width: px(800.),
            height: px(600.),
        };
        assert_eq!(
            layout.gap_control_rect(viewport, point(px(0.), px(0.))),
            None
        );
    }

    #[test]
    fn origin_leaves_room_for_the_gap_control() {
        // 窗口比作品窄时，左右各留 48 像素给作品左侧的控件，靠横向滚动看全。
        let layout = CanvasLayout {
            entries: Vec::new(),
            seams: Vec::new(),
            width: 860.0,
            height: 400.0,
            gap_px: 0,
            gap_display: 0.0,
            scale: 1.0,
            view: tokens::ViewScale::fit(),
            mode: Mode::Layout,
            frozen_frame: None,
            frozen_content: None,
        };
        let origin = layout.origin(
            Size {
                width: px(400.),
                height: px(800.),
            },
            point(px(0.), px(0.)),
        );
        assert!(
            (origin.x - 48.0).abs() < 1e-3,
            "作品比窗口宽时应留出控件空位，实际 {}",
            origin.x
        );
    }
}
