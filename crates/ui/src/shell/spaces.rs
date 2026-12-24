//! Spaces sidebar: the space-filter dropdown (searchable, with "All projects"),
//! the filtered Sessions list, and the add-space palette (⌘K-style folder
//! browser + Locations rail).
//!
//! A space = a synced project folder on this machine. The dropdown only
//! FILTERS the sidebar's session list (never the tab strip) and hosts space
//! management (add via the palette; rename/delete via row context menus).
//! Child module of `shell` so it renders straight off `Shell`'s private state.

use super::chat_list::SidebarDragRow;
use super::*;
use crate::i18n::t;
use crate::pickers::{breadcrumbs, browser_rows, completion_prefix_len, parent_path};
use chrono::{DateTime, Datelike as _, Local, NaiveDate};
use gpui::{FocusHandle, PathBuilder, canvas, point};
use holt_proto::{ChatIndicator, DriveEntry, DriveListing, FolderListing, Space};

/// Interruptible height tween for the sidebar's group/archive disclosures.
/// The rendered element owns the frame clock; this state preserves the current
/// interpolated height when a second click reverses an in-flight transition.
#[derive(Clone, Copy)]
pub(crate) struct SidebarDisclosureMotion {
    pub(super) epoch: u64,
    pub(super) from: f32,
    pub(super) to: f32,
    started: std::time::Instant,
}

impl SidebarDisclosureMotion {
    fn new(epoch: u64, from: f32, to: f32) -> Self {
        Self {
            epoch,
            from,
            to,
            started: std::time::Instant::now(),
        }
    }

    fn current(self) -> f32 {
        let total = motion::COLLAPSE
            .total()
            .mul_f32(motion::speed_scale())
            .as_secs_f32();
        let raw = if total > 0.0 {
            self.started.elapsed().as_secs_f32() / total
        } else {
            1.0
        };
        motion::lerp(self.from, self.to, motion::COLLAPSE.progress(raw))
    }

    fn animating(self) -> bool {
        self.started.elapsed()
            < motion::COLLAPSE.total().mul_f32(motion::speed_scale())
                + spaces::SIDEBAR_DISCLOSURE_TWEEN_GRACE
    }
}

struct ActiveChatRow {
    status: ChatIndicator,
    chat: holt_proto::Chat,
    folder: String,
    change_request: Option<holt_proto::ChangeRequestSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimelineBucket {
    Today,
    Yesterday,
    ThisWeek,
    Earlier,
}

impl TimelineBucket {
    const ALL: [Self; 4] = [Self::Today, Self::Yesterday, Self::ThisWeek, Self::Earlier];

    fn of(day: NaiveDate, today: NaiveDate) -> Self {
        if day >= today {
            return Self::Today;
        }
        if today - day == chrono::Duration::days(1) {
            return Self::Yesterday;
        }
        let week_start =
            today - chrono::Duration::days(today.weekday().num_days_from_monday() as i64);
        if day >= week_start {
            Self::ThisWeek
        } else {
            Self::Earlier
        }
    }

    fn rank(self) -> usize {
        Self::ALL.iter().position(|bucket| *bucket == self).unwrap()
    }

    fn key(self) -> &'static str {
        match self {
            Self::Today => "today",
            Self::Yesterday => "yesterday",
            Self::ThisWeek => "this-week",
            Self::Earlier => "earlier",
        }
    }

    fn label(self) -> SharedString {
        match self {
            Self::Today => t!("sidebar_spaces.sidebar.timeline_today").into(),
            Self::Yesterday => t!("sidebar_spaces.sidebar.timeline_yesterday").into(),
            Self::ThisWeek => t!("sidebar_spaces.sidebar.timeline_this_week").into(),
            Self::Earlier => t!("sidebar_spaces.sidebar.timeline_earlier").into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AttentionBucket {
    NeedsAttention,
    RecentlyFinished,
    Idle,
}

impl AttentionBucket {
    const ALL: [Self; 3] = [Self::NeedsAttention, Self::RecentlyFinished, Self::Idle];

    pub(super) fn of(status: ChatIndicator) -> Self {
        match status {
            ChatIndicator::Working | ChatIndicator::AwaitingInput | ChatIndicator::Errored => {
                Self::NeedsAttention
            }
            ChatIndicator::Completed => Self::RecentlyFinished,
            ChatIndicator::Idle => Self::Idle,
        }
    }

    fn rank(self) -> usize {
        Self::ALL.iter().position(|bucket| *bucket == self).unwrap()
    }

    fn key(self) -> &'static str {
        match self {
            Self::NeedsAttention => "needs-attention",
            Self::RecentlyFinished => "recently-finished",
            Self::Idle => "idle",
        }
    }

    fn label(self) -> SharedString {
        match self {
            Self::NeedsAttention => t!("sidebar_spaces.sidebar.attention_needs").into(),
            Self::RecentlyFinished => t!("sidebar_spaces.sidebar.attention_finished").into(),
            Self::Idle => t!("sidebar_spaces.sidebar.attention_idle").into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SidebarGroup {
    Project(String),
    Timeline(TimelineBucket),
    Attention(AttentionBucket),
}

impl SidebarGroup {
    fn collapse_key(&self) -> String {
        match self {
            Self::Project(id) => format!("list:{id}"),
            Self::Timeline(bucket) => format!("list:timeline:{}", bucket.key()),
            Self::Attention(bucket) => format!("list:attention:{}", bucket.key()),
        }
    }
}

const SIDEBAR_PROJECT_PREVIEW_ROWS: usize = 5;
const SIDEBAR_PROJECT_EXPAND_THRESHOLD: usize = 10;
const SIDEBAR_SESSION_TOGGLE_HEIGHT: f32 = 26.0;

/// Rows a group shows between disclosure animations. Only project groups
/// truncate: their order is already the user's chosen session order, so the
/// preview is simply the first five. Explicit expansion is keyed by space id.
fn sidebar_group_resting_row_count(
    group: Option<&SidebarGroup>,
    row_count: usize,
    expanded_projects: &std::collections::HashSet<String>,
) -> usize {
    match group {
        Some(SidebarGroup::Project(id))
            if row_count > SIDEBAR_PROJECT_EXPAND_THRESHOLD && !expanded_projects.contains(id) =>
        {
            SIDEBAR_PROJECT_PREVIEW_ROWS
        }
        _ => row_count,
    }
}

/// Whether a project group is long enough to fold its session list behind a
/// "Show more" row.
fn sidebar_group_has_session_toggle(group: Option<&SidebarGroup>, row_count: usize) -> bool {
    matches!(group, Some(SidebarGroup::Project(_))) && row_count > SIDEBAR_PROJECT_EXPAND_THRESHOLD
}

/// Paint geometry for an expanded project's tree guide, in the guide
/// layer's local coordinates (origin at the bottom of the header's folder
/// glyph). `None` when the group has no visible chats.
#[derive(Clone, Copy, Debug, PartialEq)]
struct SidebarTreeGuide {
    line_x: f32,
    start_y: f32,
    row_count: usize,
    row_height: f32,
    branch_end_x: f32,
}

fn sidebar_tree_guide_row_center(index: usize, row_height: f32) -> f32 {
    let body_top =
        SIDEBAR_SECTION_GAP + SIDEBAR_DISCLOSURE_HEADER_HEIGHT + SIDEBAR_DISCLOSURE_BODY_INSET;
    body_top + index as f32 * (row_height + SIDEBAR_LIST_GAP) + row_height / 2.0
}

/// Whole device-pixel width for a 1 logical px hairline at `scale`.
/// Floors above 1px so 1.25x/1.5x/1.75x keep a crisp 1px rule instead of
/// thickening past 1 logical px, while 1x/2x/3x remain exactly 1 logical px.
fn sidebar_tree_guide_stroke_device_px(scale: f32) -> f32 {
    (SIDEBAR_TREE_GUIDE_STROKE * scale.max(1.0))
        .floor()
        .max(1.0)
}

/// Snap a stroke centre to the device-pixel grid for its device-pixel width:
/// odd widths sit on a pixel centre (`k + 0.5`), even widths sit on a pixel
/// boundary (`k.0`), so lines never straddle an extra pixel with AA blur.
fn snap_sidebar_tree_guide_stroke(value: f32, scale: f32, stroke_device_px: f32) -> f32 {
    let scale = scale.max(1.0);
    let half = (stroke_device_px % 2.0) * 0.5;
    (((value * scale) - half).round() + half) / scale
}

fn sidebar_tree_guide(row_count: usize, row_height: f32) -> Option<SidebarTreeGuide> {
    if row_count == 0 {
        return None;
    }
    Some(SidebarTreeGuide {
        line_x: SIDEBAR_TREE_GUIDE_X,
        start_y: SIDEBAR_TREE_GUIDE_START_INSET,
        row_count,
        row_height,
        branch_end_x: SIDEBAR_TREE_GUIDE_X + SIDEBAR_TREE_GUIDE_BRANCH,
    })
}

/// Quiet overlay for an expanded project: a trunk under the folder and a
/// rounded branch into every nested chat, ending at the last row's centre.
/// Clipped and animated in lockstep with the group's disclosure body.
/// Paint-only — it does not take hits or change row layout.
fn sidebar_project_tree_guide(
    theme: &Theme,
    collapse_key: &str,
    row_count: usize,
    row_height: f32,
    target_body_height: f32,
    content_height: f32,
    disclosure_motion: Option<SidebarDisclosureMotion>,
) -> Option<AnyElement> {
    let guide = sidebar_tree_guide(row_count, row_height)?;
    let color = theme.text_faint.opacity(0.55);
    let selector_key = collapse_key.to_owned();
    let stem_height = SIDEBAR_TREE_GUIDE_STEM_HEIGHT;
    let paint = canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let scale = window.scale_factor().max(1.0);
            let stroke_device_px = sidebar_tree_guide_stroke_device_px(scale);
            let stroke_width = stroke_device_px / scale;
            let origin_x = f32::from(bounds.origin.x);
            let origin_y = f32::from(bounds.origin.y);
            let snap_x = |value: f32| {
                snap_sidebar_tree_guide_stroke(origin_x + value, scale, stroke_device_px)
            };
            let snap_y = |value: f32| {
                snap_sidebar_tree_guide_stroke(origin_y + value, scale, stroke_device_px)
            };
            let x = snap_x(guide.line_x);
            // Round the radius to whole device pixels so `center_y - start_y`
            // and `curve_x - x` stay equal and both endpoints land cleanly on
            // the same pixel-grid offset as the trunk and tail.
            let radius = (SIDEBAR_TREE_GUIDE_RADIUS * scale).round().max(1.0) / scale;
            let curve_x = px(x + radius);
            let tail_x = px(snap_x(guide.branch_end_x).max(x + radius));
            let x = px(x);
            let mut stroke = PathBuilder::stroke(px(stroke_width));
            // Each child is one stroke: trunk down to the turn, the quarter
            // curve, then the horizontal tail. The next child starts where
            // that turn left the trunk, so the joint is not painted twice.
            let mut trunk_y = snap_y(guide.start_y);
            for index in 0..guide.row_count {
                let center_local =
                    sidebar_tree_guide_row_center(index, guide.row_height) - SIDEBAR_TREE_GUIDE_TOP;
                let center_y = snap_y(center_local);
                let start_y = center_y - radius;
                stroke.move_to(point(x, px(trunk_y)));
                stroke.line_to(point(x, px(start_y)));
                stroke.arc_to(
                    point(px(radius), px(radius)),
                    px(0.0),
                    false,
                    false,
                    point(curve_x, px(center_y)),
                );
                stroke.line_to(point(tail_x, px(center_y)));
                trunk_y = start_y;
            }
            if let Ok(path) = stroke.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size_full();
    let frame = div()
        .absolute()
        .top(px(SIDEBAR_TREE_GUIDE_TOP))
        .left_0()
        .right_0()
        .overflow_hidden()
        .debug_selector(move || format!("sidebar-tree-guide-{selector_key}"));
    let inner = div()
        .w_full()
        .h(px(stem_height + content_height))
        .child(paint);
    let Some(tween) = disclosure_motion else {
        return Some(
            frame
                .h(px(stem_height + target_body_height))
                .child(inner)
                .into_any_element(),
        );
    };
    let denominator = content_height.max(1.0);
    // Match `render_sidebar_disclosure_body`: group disclosures fade and drift
    // as they clip; Show more / Show less only clips.
    let fades = tween.to <= 0.0 || tween.from <= 0.0;
    let inner = inner.with_animation(
        SharedString::from(format!(
            "sidebar-tree-guide-content-{collapse_key}-{}",
            tween.epoch
        )),
        motion::COLLAPSE.animation(),
        move |el, t| {
            let height = motion::lerp(tween.from, tween.to, t);
            let reveal = if fades {
                (height / denominator).clamp(0.0, 1.0)
            } else {
                1.0
            };
            el.opacity(reveal).relative().top(px(-4.0 * (1.0 - reveal)))
        },
    );
    Some(
        frame
            .with_animation(
                SharedString::from(format!("sidebar-tree-guide-{collapse_key}-{}", tween.epoch)),
                motion::COLLAPSE.animation(),
                move |el, t| {
                    let height = motion::lerp(tween.from, tween.to, t);
                    el.h(px(stem_height + height))
                },
            )
            .child(inner)
            .into_any_element(),
    )
}

fn sidebar_group_body_height(row_count: usize, row_height: f32, toggle: bool) -> f32 {
    let children = row_count + usize::from(toggle);
    SIDEBAR_DISCLOSURE_BODY_INSET
        + row_height * row_count as f32
        + if toggle {
            SIDEBAR_SESSION_TOGGLE_HEIGHT
        } else {
            0.0
        }
        + SIDEBAR_LIST_GAP * children.saturating_sub(1) as f32
}

fn sidebar_recency(chat: &holt_proto::Chat) -> DateTime<Utc> {
    chat.last_message_at.unwrap_or(chat.created_at)
}

fn format_timeline_timestamp<Tz: chrono::TimeZone>(at: DateTime<Tz>, today: NaiveDate) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match TimelineBucket::of(at.date_naive(), today) {
        TimelineBucket::Today | TimelineBucket::Yesterday => at.format("%H:%M").to_string(),
        TimelineBucket::ThisWeek => at.format("%a %H:%M").to_string(),
        TimelineBucket::Earlier if at.year() == today.year() => at.format("%b %-d").to_string(),
        TimelineBucket::Earlier => at.format("%b %-d, %Y").to_string(),
    }
}

fn format_attention_timestamp(
    at: DateTime<Utc>,
    now: DateTime<Utc>,
    status: ChatIndicator,
) -> String {
    let time = format_time_ago(at, now);
    if time == "now" || AttentionBucket::of(status) == AttentionBucket::NeedsAttention {
        time
    } else {
        t!("sidebar_spaces.sidebar.attention_time_ago", time = time).into_owned()
    }
}

type SidebarChatRows = Vec<(ChatIndicator, holt_proto::Chat)>;
type ChatGroups = Vec<(Option<SidebarGroup>, SidebarChatRows)>;

/// Group one already-sorted list. Pinned chats keep their flat leading section;
/// project groups follow the space display order (`space_ranks`, from
/// [`crate::state::AppState::spaces_sorted`]) so a message sent in a project never
/// moves its section (user report), while timeline and attention buckets
/// always use their defined order regardless of the row sort within them.
fn group_sidebar_chats(
    rows: SidebarChatRows,
    organization: SidebarOrganization,
    now: DateTime<Utc>,
    space_ranks: &std::collections::HashMap<&str, usize>,
) -> ChatGroups {
    let (pinned, rest): (Vec<_>, Vec<_>) = rows.into_iter().partition(|(_, chat)| chat.pinned);
    let today = now.with_timezone(&Local).date_naive();
    let mut groups: ChatGroups = Vec::new();
    if !pinned.is_empty() {
        groups.push((None, pinned));
    }
    let timeline = organization == SidebarOrganization::ByTimeline;
    let attention = organization == SidebarOrganization::ByAttention;
    let mut grouped: ChatGroups = Vec::new();
    for row in rest {
        let group = {
            let (status, chat) = &row;
            if timeline {
                SidebarGroup::Timeline(TimelineBucket::of(
                    sidebar_recency(chat).with_timezone(&Local).date_naive(),
                    today,
                ))
            } else if attention {
                SidebarGroup::Attention(AttentionBucket::of(*status))
            } else {
                SidebarGroup::Project(chat.space_id.clone().unwrap_or_else(|| "unknown".into()))
            }
        };
        if let Some((_, existing)) = grouped
            .iter_mut()
            .find(|(existing, _)| existing.as_ref() == Some(&group))
        {
            existing.push(row);
        } else {
            grouped.push((Some(group), vec![row]));
        }
    }
    if timeline || attention {
        grouped.sort_by_key(|(group, _)| match group {
            Some(SidebarGroup::Timeline(bucket)) => bucket.rank(),
            Some(SidebarGroup::Attention(bucket)) => bucket.rank(),
            _ => 0,
        });
    } else {
        // Project sections hold still at the space display order — the same
        // rows the space picker and the filter menu list. Sections whose
        // space the map does not know (the dangling "unknown" pseudo-group)
        // trail the ranked ones in first-row order (stable sort).
        grouped.sort_by_key(|(group, _)| match group {
            Some(SidebarGroup::Project(id)) => {
                space_ranks.get(id.as_str()).copied().unwrap_or(usize::MAX)
            }
            _ => 0,
        });
    }
    groups.extend(grouped);
    groups
}

/// `manual` ranks chat ids by [`UiSettings::sidebar_order`]; only
/// [`SidebarSort::Manual`] reads it. Chats it has not ranked yet (new
/// sessions) lead, newest first.
/// A failed folder browse, translated where the `RpcError` is still typed:
/// transport-shaped failures read as the engine being unreachable, while
/// anything the engine said about the folder itself (a path that doesn't
/// exist, permission walls) shows as itself.
fn folder_browse_error(error: &holt_rpc::RpcError) -> String {
    match error {
        holt_rpc::RpcError::Transport(_) | holt_rpc::RpcError::Closed => {
            t!("sidebar_spaces.errors.engine_unresponsive").into()
        }
        _ => error.to_string(),
    }
}

fn compare_sidebar_chats(
    sort: SidebarSort,
    manual: &std::collections::HashMap<&str, usize>,
    left: &holt_proto::Chat,
    right: &holt_proto::Chat,
) -> std::cmp::Ordering {
    let by_created = || right.created_at.cmp(&left.created_at);
    let primary = match sort {
        SidebarSort::Created => by_created(),
        SidebarSort::LastUpdated => sidebar_recency(right).cmp(&sidebar_recency(left)),
        SidebarSort::Manual => {
            match (manual.get(left.id.as_str()), manual.get(right.id.as_str())) {
                (Some(l), Some(r)) => l.cmp(r),
                (None, Some(_)) => std::cmp::Ordering::Less,
                (Some(_), None) => std::cmp::Ordering::Greater,
                (None, None) => by_created(),
            }
        }
    };
    primary.then_with(|| left.id.cmp(&right.id))
}

fn manual_ranks(order: &[String]) -> std::collections::HashMap<&str, usize> {
    order
        .iter()
        .enumerate()
        .map(|(ix, id)| (id.as_str(), ix))
        .collect()
}

/// The space-filter dropdown, `Some` while open. The same searchable-menu
/// recipe as the composer's ref picker: filter input on top
/// (`PaletteSearch` context so ↑↓/⏎ bubble to the card), ranked substring
/// rows, keyboard highlight.
pub(super) struct SpacesMenu {
    search: Entity<ComposerInput>,
    /// Keyboard highlight within [`Shell::spaces_menu_rows`].
    active: usize,
    /// Tracked on the card — puts it on the keyboard dispatch path while the
    /// search input holds focus (the structure every working picker uses).
    focus: FocusHandle,
    list_scroll: gpui::ScrollHandle,
    _search_events: Subscription,
}

/// The sidebar view-options card's rows, in draw order. The keyboard cursor
/// indexes THIS list, so the section headings are painted between rows rather
/// than living in it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SidebarViewRow {
    Organization(SidebarOrganization),
    Sort(SidebarSort),
}

const SIDEBAR_VIEW_ROWS: [SidebarViewRow; 6] = [
    SidebarViewRow::Organization(SidebarOrganization::ByProject),
    SidebarViewRow::Organization(SidebarOrganization::ByTimeline),
    SidebarViewRow::Organization(SidebarOrganization::ByAttention),
    SidebarViewRow::Sort(SidebarSort::LastUpdated),
    SidebarViewRow::Sort(SidebarSort::Created),
    SidebarViewRow::Sort(SidebarSort::Manual),
];

/// Index into [`SIDEBAR_VIEW_ROWS`] where the Sort section starts.
const SIDEBAR_VIEW_SORT_START: usize = 3;

/// The sidebar's view-options trigger, edge to edge.
const SIDEBAR_VIEW_TRIGGER_SIZE: f32 = 29.0;

/// Whether the view-options trigger fits on the titlebar row: its left edge
/// — the sidebar's width less its own size and the sidebar's right gutter —
/// must stay at or right of `content_start`, where the window-control
/// cluster parks whatever follows it.
fn sidebar_view_trigger_clears_cluster(sidebar_width: f32, content_start: f32) -> bool {
    sidebar_width - SIDEBAR_VIEW_TRIGGER_SIZE - Theme::SPACE_SM >= content_start
}

/// The sidebar view-options dropdown (project/timeline/attention grouping and
/// session sort order), `Some` while open.
pub(super) struct SidebarViewMenu {
    /// Keyboard highlight within [`SIDEBAR_VIEW_ROWS`].
    active: usize,
    /// Tracked on the card — the keyboard dispatch path while it holds focus.
    focus: FocusHandle,
}

/// One line of hover help on the square sidebar view-options trigger.
struct SidebarTooltip(SharedString);

impl Render for SidebarTooltip {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx);
        div()
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.surface_raised)
            .shadow_md()
            .text_size(crate::typography::ui_rems(11.0))
            .text_color(theme.text)
            .child(self.0.clone())
    }
}

// With the search field and card insets, this gives the project picker a
// bounded maximum footprint while retaining an internal scroll region for
// larger project lists.
const SPACES_MENU_LIST_MAX_HEIGHT: f32 = 336.0;
// Sidebar rhythm: every first-level surface shares Theme's 8px inline edge;
// list items stay tightly related at 2px, and group boundaries get one 8px
// beat of air so a space's block reads at a glance (reference layout).
// Disclosure content gets a small 4px handoff from its header without
// leaving dead space while collapsed.
const SIDEBAR_SECTION_GAP: f32 = 8.0;
const SIDEBAR_DISCLOSURE_HEADER_HEIGHT: f32 = 30.0;
const SIDEBAR_DISCLOSURE_BODY_INSET: f32 = 4.0;
/// Folder glyph is 16px, centered in the header's 8px leading pad, so the
/// guide sits on that glyph's vertical midline.
const SIDEBAR_TREE_GUIDE_X: f32 = Theme::SPACE_SM + 8.0;
const SIDEBAR_TREE_GUIDE_STROKE: f32 = 1.0;
/// Rounded corner from the trunk into a nested chat, ending at the row centre.
/// 10px gives the quarter-turn enough pixels to read as a curve.
const SIDEBAR_TREE_GUIDE_RADIUS: f32 = 10.0;
/// Straight run after the curve, so the branch reads as a line pointing at the chat.
const SIDEBAR_TREE_GUIDE_TAIL: f32 = 8.0;
/// How far each branch reaches toward its chat, still left of the row wash.
const SIDEBAR_TREE_GUIDE_BRANCH: f32 = SIDEBAR_TREE_GUIDE_RADIUS + SIDEBAR_TREE_GUIDE_TAIL;
/// Breathing room between the end of the guide tail and the nested row wash.
const SIDEBAR_TREE_GUIDE_WASH_GAP: f32 = 2.0;
/// Left inset for nested project rows' hover/selected wash so the guide sits
/// outside the wash. Shared with `chat_list` so wash and content stay aligned.
pub(super) const SIDEBAR_NESTED_ROW_WASH_INSET: f32 =
    SIDEBAR_TREE_GUIDE_X + SIDEBAR_TREE_GUIDE_BRANCH + SIDEBAR_TREE_GUIDE_WASH_GAP;
const SIDEBAR_TREE_GUIDE_FOLDER_SIZE: f32 = 16.0;
/// Clip top for the tree-guide layer: the bottom edge of the header's folder glyph.
const SIDEBAR_TREE_GUIDE_TOP: f32 = SIDEBAR_SECTION_GAP
    + (SIDEBAR_DISCLOSURE_HEADER_HEIGHT - SIDEBAR_TREE_GUIDE_FOLDER_SIZE) / 2.0
    + SIDEBAR_TREE_GUIDE_FOLDER_SIZE;
/// Vertical gap between the folder glyph and the trunk's start inside the guide layer.
const SIDEBAR_TREE_GUIDE_START_INSET: f32 = 1.0;
/// Height of the guide segment spanning from `SIDEBAR_TREE_GUIDE_TOP` to the body's top.
const SIDEBAR_TREE_GUIDE_STEM_HEIGHT: f32 =
    SIDEBAR_SECTION_GAP + SIDEBAR_DISCLOSURE_HEADER_HEIGHT - SIDEBAR_TREE_GUIDE_TOP;
const SIDEBAR_DISCLOSURE_SECTION_HEIGHT: f32 =
    SIDEBAR_SECTION_GAP + SIDEBAR_DISCLOSURE_HEADER_HEIGHT;
pub(super) const SIDEBAR_DISCLOSURE_TWEEN_GRACE: std::time::Duration =
    std::time::Duration::from_millis(120);

/// Quieter than the project label (`text_muted`), strong enough to notice.
const SIDEBAR_CHEVRON_OPACITY: f32 = 0.88;

fn sidebar_disclosure_chevron(
    theme: &Theme,
    collapsed: bool,
    disclosure_motion: Option<SidebarDisclosureMotion>,
    motion_key: &str,
) -> AnyElement {
    let chevron = div()
        .flex_none()
        .size(px(12.0))
        .debug_selector(move || format!("sidebar-chevron-{motion_key}"))
        .child(
            icon(if collapsed {
                icons::ALT_ARROW_RIGHT
            } else {
                icons::ALT_ARROW_DOWN
            })
            .size(px(12.0))
            .text_color(theme.text_muted.opacity(SIDEBAR_CHEVRON_OPACITY)),
        );
    if let Some(tween) = disclosure_motion {
        chevron
            .with_animation(
                SharedString::from(format!(
                    "sidebar-disclosure-chevron-{motion_key}-{}",
                    tween.epoch
                )),
                motion::CHEVRON.animation(),
                |el, t| el.opacity(0.35 + 0.65 * t),
            )
            .into_any_element()
    } else {
        chevron.into_any_element()
    }
}

/// A group's disclosure header: optional leading glyph, name, and the
/// chevron at the right edge. Project groups swap that chevron for a
/// new-session plus on hover. `group_key` scopes that swap so only this
/// header reacts; the header carries the row's quiet hover wash.
fn sidebar_disclosure_header(
    theme: &Theme,
    label: SharedString,
    leading: Option<AnyElement>,
    group_key: SharedString,
    plus: Option<AnyElement>,
    chevron: AnyElement,
) -> gpui::Div {
    let wash = crate::theme::ink(0.04);
    let hover_key = group_key.clone();
    let swaps_for_plus = plus.is_some();
    div()
        .group(group_key)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .h(px(SIDEBAR_DISCLOSURE_HEADER_HEIGHT))
        .px(px(Theme::SPACE_SM))
        .rounded(px(Theme::CONTROL_RADIUS))
        .cursor_pointer()
        .hover(move |el| el.bg(wash))
        .when_some(leading, |el, leading| el.child(leading))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(crate::typography::ui_rems(13.0))
                .text_color(theme.text_muted)
                .child(label),
        )
        .child(
            div()
                .relative()
                .flex_none()
                // One 20px slot for both states: the chevron and the plus
                // stack in it, so the hover swap is a cross-fade and their
                // glyphs share the slot's centre.
                .w(px(20.0))
                .h(px(20.0))
                .mr(px(-4.0))
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        // The plus replaces the chevron under the pointer.
                        .when(swaps_for_plus, |el| {
                            el.group_hover(hover_key, |el| el.opacity(0.0))
                        })
                        .child(chevron),
                )
                .children(plus),
        )
}

/// One row of the open dropdown, in display order.
#[derive(Clone, PartialEq)]
pub(super) enum SpacesMenuRow {
    All,
    Space(String),
    AddSpace,
}

/// The sidebar filter bar and its "All projects" option use the 2x2 grid glyph
/// instead of a folder so the filter trigger stays distinct from the project
/// group headers directly beneath it.
const SPACES_FILTER_ICON: &str = icons::WIDGET;

fn spaces_menu_row_icon(row: &SpacesMenuRow) -> &'static str {
    match row {
        SpacesMenuRow::All => SPACES_FILTER_ICON,
        SpacesMenuRow::Space(id) => crate::space_labels::space_icon(id),
        SpacesMenuRow::AddSpace => icons::PLUS,
    }
}

/// The add-space palette (a command-K surface, summoned by ⌘K): search bar
/// across the top, folder browser on the left, a Locations rail on the right,
/// kbd-hint footer. One surface — picking a drive in the rail rebrowses in
/// place, no step wizard.
pub(super) struct AddSpaceFlow {
    /// Filter input; Enter descends into the highlighted folder. Carries the
    /// tab-completion ghost (the faint suffix ⇥ accepts), and a trailing `/`
    /// on a folder-naming query descends immediately.
    search: Entity<ComposerInput>,
    browser: Loadable<FolderListing>,
    /// This machine's mounted drives/volumes (the rail's Locations rows).
    /// Best-effort: an error just leaves the section at Home only.
    drives: Loadable<Vec<DriveEntry>>,
    /// Requested browser path (`None` = home).
    browser_path: Option<String>,
    /// The local home dir (the path a `None` browse resolved to) —
    /// breadcrumbs fold everything up to here into the home crumb.
    home: Option<String>,
    /// Best-effort git seed for the CURRENT browser path (known when we
    /// descended through an entry whose `is_repo` we saw; the engine's
    /// SpacesSync re-verifies either way).
    browser_repo: bool,
    /// Keyboard highlight within the FILTERED folder rows.
    active: usize,
    submit_busy: bool,
    error: Option<SharedString>,
    /// Tracked on the card (`track_focus`) — puts the card on the keyboard
    /// dispatch path so ↑↓/⌫/esc reach `add_space_key` while the search input
    /// holds focus (the structure every working picker uses).
    focus: FocusHandle,
    /// Folder-list scroll — keyboard navigation keeps the highlighted row in
    /// view (`scroll_to_item`).
    list_scroll: gpui::ScrollHandle,
    focus_pending: bool,
    load_task: Option<Task<()>>,
    drives_task: Option<Task<()>>,
    submit_task: Option<Task<()>>,
    _search_events: Subscription,
}

/// One row of the rail's Locations section: home, or a mounted drive
/// (by index into the flow's loaded drive list).
#[derive(Clone, Copy, PartialEq, Eq)]
enum LocationRow {
    Home,
    Drive(usize),
}

/// Segment-aware "is `path` at or under `base`" (`/media/a` is not under
/// `/media/ab`); a root base covers everything.
fn path_under(path: &str, base: &str) -> bool {
    let base = base.trim_end_matches('/');
    base.is_empty() || path == base || path.starts_with(&format!("{base}/"))
}

/// The palette footer's tiny verb, localized: the shared `popover::key_hint`
/// types its label as `&'static str` (a component this group does not own),
/// so these three helpers mirror its exact recipe beside the one footer that
/// needs catalog text. Keep the geometry in lockstep with popover.rs.
fn palette_key_verb(theme: &Theme, label: std::borrow::Cow<'static, str>) -> gpui::Div {
    div()
        .text_size(crate::typography::ui_rems(10.5))
        .text_color(theme.text_muted.opacity(0.45))
        .child(label)
}

pub(super) fn palette_key_hint(
    theme: &Theme,
    icon_path: &'static str,
    label: std::borrow::Cow<'static, str>,
) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .child(
            popover::key_cap(theme).child(
                icon(icon_path)
                    .size(px(12.5))
                    .text_color(theme.text_muted.opacity(0.7)),
            ),
        )
        .child(palette_key_verb(theme, label))
}

pub(super) fn palette_key_hint_text(
    theme: &Theme,
    cap: &'static str,
    label: std::borrow::Cow<'static, str>,
) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .child(
            popover::key_cap(theme)
                .text_size(crate::typography::ui_rems(11.0))
                .font_family(theme.font_mono.clone())
                .text_color(theme.text_muted.opacity(0.7))
                .child(cap),
        )
        .child(palette_key_verb(theme, label))
}

pub(super) fn palette_key_hint_pair(
    theme: &Theme,
    first: &'static str,
    second: &'static str,
    label: std::borrow::Cow<'static, str>,
) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .child(
            popover::key_cap(theme)
                .child(
                    icon(first)
                        .size(px(12.5))
                        .text_color(theme.text_muted.opacity(0.7)),
                )
                .child(
                    div()
                        .w(px(1.0))
                        .h(px(11.0))
                        .bg(crate::theme::hairline(0.10)),
                )
                .child(
                    icon(second)
                        .size(px(12.5))
                        .text_color(theme.text_muted.opacity(0.7)),
                ),
        )
        .child(palette_key_verb(theme, label))
}

/// The space-row Rename dialog (same shape as [`RenameChatDialog`]).
pub(super) struct RenameSpaceDialog {
    pub space_id: String,
    pub input: Entity<ComposerInput>,
    pub focus_pending: bool,
    pub _events: Subscription,
}

impl Shell {
    fn begin_sidebar_disclosure_motion(
        &mut self,
        key: &str,
        resting_height: f32,
        target_height: f32,
    ) {
        let previous = self.sidebar_disclosure_motion.get(key).copied();
        let from = previous
            .filter(|motion| motion.animating())
            .map(SidebarDisclosureMotion::current)
            .unwrap_or(resting_height);
        let epoch = previous.map_or(1, |motion| motion.epoch + 1);
        self.sidebar_disclosure_motion.insert(
            key.to_owned(),
            SidebarDisclosureMotion::new(epoch, from, target_height),
        );
    }

    fn render_sidebar_disclosure_body(
        &self,
        key: &str,
        target_height: f32,
        content_height: f32,
        content: AnyElement,
    ) -> AnyElement {
        let selector_key = key.to_owned();
        let frame = div()
            .debug_selector(move || format!("sidebar-disclosure-body-{selector_key}"))
            .w_full()
            .flex_none()
            .overflow_hidden();
        let Some(tween) = self
            .sidebar_disclosure_motion
            .get(key)
            .copied()
            .filter(|motion| motion.animating())
        else {
            return frame.h(px(target_height)).child(content).into_any_element();
        };
        let denominator = content_height.max(1.0);
        // Group disclosures fade and drift as they clip; the session preview
        // only clips, so its existing rows do not dim when it grows back in.
        let fades = tween.to <= 0.0 || tween.from <= 0.0;
        // Keep the clip anchored while its contents fade and drift inside it,
        // so the paint offset never compounds the height layout's movement.
        let content = div()
            .w_full()
            .with_animation(
                SharedString::from(format!("sidebar-disclosure-content-{key}-{}", tween.epoch)),
                motion::COLLAPSE.animation(),
                move |el, t| {
                    let height = motion::lerp(tween.from, tween.to, t);
                    let reveal = if fades {
                        (height / denominator).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    el.opacity(reveal).relative().top(px(-4.0 * (1.0 - reveal)))
                },
            )
            .child(content);
        frame
            .with_animation(
                SharedString::from(format!("sidebar-disclosure-{key}-{}", tween.epoch)),
                motion::COLLAPSE.animation(),
                move |el, t| {
                    let height = motion::lerp(tween.from, tween.to, t);
                    el.h(px(height))
                },
            )
            .child(content)
            .into_any_element()
    }

    // ---- space filter ----

    /// Set the sidebar's session filter (`None` = All spaces). On the
    /// new-session canvas the space context follows the filter — the canvas
    /// default is "the space you're looking at".
    pub(super) fn set_space_filter(&mut self, filter: Option<String>, cx: &mut Context<Self>) {
        self.settings.space_filter = filter.clone();
        if let Some(space_id) = filter
            && self.state.read(cx).selected_chat.is_none()
        {
            self.state.update(cx, |s, cx| s.select_space(space_id, cx));
        }
        self.close_spaces_menu(cx);
        self.schedule_save(cx);
        cx.notify();
    }

    /// Close the space-filter dropdown through the exit animation (no-op when
    /// it isn't open). Every close path funnels here so the menu always
    /// animates out instead of vanishing.
    fn close_spaces_menu(&mut self, cx: &mut Context<Self>) {
        if self.spaces_menu.begin_close() {
            popover::reap_popup(cx, |shell: &mut Self| &mut shell.spaces_menu);
            cx.notify();
        }
    }

    /// Land in a just-added space: filter the sidebar to it and open the
    /// new-session canvas there.
    pub(super) fn land_in_space(&mut self, space_id: String, cx: &mut Context<Self>) {
        self.route = Route::Chat;
        self.settings.space_filter = Some(space_id.clone());
        self.settings.last_space_id = Some(space_id.clone());
        self.state.update(cx, |s, cx| {
            s.select_space(space_id, cx);
            s.select_chat(None, cx);
        });
        self.schedule_save(cx);
        cx.notify();
    }

    /// A group header's plus: start a session in that space — the new-session
    /// canvas targets it, without moving the sidebar's filter (the groups all
    /// stay visible, unlike the add-flow's landing).
    pub(super) fn new_session_in_space(&mut self, space_id: String, cx: &mut Context<Self>) {
        self.route = Route::Chat;
        self.settings.last_space_id = Some(space_id.clone());
        self.state.update(cx, |s, cx| {
            s.select_space(space_id, cx);
            s.select_chat(None, cx);
        });
        self.schedule_save(cx);
        cx.notify();
    }

    // ---- sidebar sections ----

    /// The filter's display rows: "All projects", then spaces matching the
    /// search (ranked — `popover::filter_indices`), then "New project…".
    /// "All" only shows on an empty query (searching means hunting a space).
    fn spaces_menu_rows(&self, cx: &App) -> Vec<SpacesMenuRow> {
        let query = self
            .spaces_menu
            .get()
            .map(|menu| menu.search.read(cx).text().to_string())
            .unwrap_or_default();
        let state = self.state.read(cx);
        let spaces = state.spaces_sorted();
        let names: Vec<String> = spaces
            .iter()
            .map(|s| crate::space_labels::space_label(s).to_string())
            .collect();
        let mut rows: Vec<SpacesMenuRow> = Vec::new();
        if query.trim().is_empty() {
            rows.push(SpacesMenuRow::All);
        }
        rows.extend(
            popover::filter_indices(&query, &names)
                .into_iter()
                .map(|ix| SpacesMenuRow::Space(spaces[ix].id.clone())),
        );
        rows.push(SpacesMenuRow::AddSpace);
        rows
    }

    fn open_spaces_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The trigger row hosts two cards — only one may float beneath it.
        self.close_sidebar_view_menu(cx);
        // "PaletteSearch" context: ↑↓/⏎ stay unbound in the input and bubble
        // to the card's key handler.
        let search = cx.new(|cx| {
            ComposerInput::with_context(
                t!("sidebar_spaces.spaces.filter.search_placeholder"),
                "PaletteSearch",
                cx,
            )
        });
        let search_events = cx.subscribe(&search, |this: &mut Shell, _, event, cx| {
            if matches!(event, ComposerInputEvent::Edited) {
                if let Some(menu) = this.spaces_menu.open_mut() {
                    menu.active = 0;
                }
                cx.notify();
            }
        });
        // The highlight starts ON the current filter row.
        let current = self.settings.space_filter.clone();
        let handle = search.read(cx).focus_handle(cx);
        self.spaces_menu.open(SpacesMenu {
            search,
            active: 0,
            focus: cx.focus_handle(),
            list_scroll: gpui::ScrollHandle::new(),
            _search_events: search_events,
        });
        let rows = self.spaces_menu_rows(cx);
        let start = match &current {
            None => 0,
            Some(id) => rows
                .iter()
                .position(|row| matches!(row, SpacesMenuRow::Space(s) if s == id))
                .unwrap_or(0),
        };
        if let Some(menu) = self.spaces_menu.open_mut() {
            menu.active = start;
        }
        // Focusable before first paint (the add-space palette's proven order).
        window.focus(&handle, cx);
        cx.notify();
    }

    fn activate_spaces_menu_row(&mut self, row: SpacesMenuRow, cx: &mut Context<Self>) {
        match row {
            SpacesMenuRow::All => self.set_space_filter(None, cx),
            SpacesMenuRow::Space(id) => self.set_space_filter(Some(id), cx),
            SpacesMenuRow::AddSpace => {
                self.close_spaces_menu(cx);
                self.open_add_space(cx);
            }
        }
    }

    /// Dropdown keys (bubbling from the focused search input): ↑↓ navigate,
    /// ⏎ activates the highlighted row, esc closes.
    fn spaces_menu_key(&mut self, event: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        // The card stays mounted (and focused) through the exit animation —
        // keys must not drive a dying menu.
        if !self.spaces_menu.is_open() {
            return;
        }
        let key = popover::classify_key(
            event.keystroke.key.as_str(),
            event.keystroke.modifiers.platform,
            event.keystroke.modifiers.control,
        );
        match key {
            popover::MenuKey::Escape => {
                self.close_spaces_menu(cx);
            }
            popover::MenuKey::Up | popover::MenuKey::Down => {
                let count = self.spaces_menu_rows(cx).len();
                let delta = if key == popover::MenuKey::Up { -1 } else { 1 };
                if let Some(menu) = self.spaces_menu.open_mut() {
                    menu.active = popover::menu_step(Some(menu.active), count, delta).unwrap_or(0);
                    menu.list_scroll.scroll_to_item(menu.active);
                    cx.notify();
                }
            }
            popover::MenuKey::Enter | popover::MenuKey::ModEnter => {
                let row = {
                    let active = self.spaces_menu.get().map(|m| m.active).unwrap_or(0);
                    self.spaces_menu_rows(cx).get(active).cloned()
                };
                if let Some(row) = row {
                    self.activate_spaces_menu_row(row, cx);
                }
            }
            popover::MenuKey::Backspace | popover::MenuKey::Other => {}
        }
    }

    /// The view-options trigger's titlebar-row home: floats over the
    /// sidebar's top-right corner, matching the reference's top nav row —
    /// only while that keeps it clear of the window-control cluster
    /// ([`Shell::sidebar_view_trigger_on_titlebar`]); otherwise the trigger
    /// sits beside the project filter. The settings nav owns this column.
    pub(super) fn render_sidebar_view_overlay(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if !self.sidebar_view_trigger_on_titlebar() {
            return div().into_any_element();
        }
        let width = self.eval_tween(self.sidebar_tween, self.sidebar_target());
        let theme = Theme::of(cx).clone();
        div()
            .absolute()
            .top(px(Theme::TITLEBAR_TOP_PAD))
            .left(px(width - SIDEBAR_VIEW_TRIGGER_SIZE - Theme::SPACE_SM))
            .h(px(Theme::TITLEBAR_HEIGHT - Theme::TITLEBAR_TOP_PAD))
            .flex()
            .items_center()
            .child(self.render_sidebar_view_trigger(&theme, cx))
            .into_any_element()
    }

    /// Whether the view-options trigger rides the titlebar row this frame.
    /// It follows the sidebar's (tweened) right edge while the cluster stays
    /// pinned at the window's top-left, so below some width a narrower
    /// sidebar slides it onto the new-session `+` (issue #127): it stays on
    /// the row only while its left edge clears the cluster's parking line —
    /// the one the session title parks on once the sidebar collapses.
    /// Windows draws its chrome as a flow strip: no such row there.
    fn sidebar_view_trigger_on_titlebar(&self) -> bool {
        !cfg!(target_os = "windows")
            && !matches!(self.route, Route::Settings(_))
            && sidebar_view_trigger_clears_cluster(
                self.eval_tween(self.sidebar_tween, self.sidebar_target()),
                self.collapsed_content_start(),
            )
    }

    /// Its other home, beside the project filter: always on Windows, and
    /// wherever the sidebar's resting width leaves the titlebar row no
    /// room. Judged on the resting width, not the tweened one, so an
    /// opening sidebar does not flash it through the filter row on its way
    /// up to the titlebar. A collapsed sidebar mounts it nowhere: clipped
    /// to nothing, it would still be the sidebar's keyboard tab stop.
    fn sidebar_view_trigger_in_filter_row(&self) -> bool {
        if self.settings.sidebar_collapsed {
            return false;
        }
        cfg!(target_os = "windows")
            || !sidebar_view_trigger_clears_cluster(
                self.sidebar_target(),
                self.collapsed_content_start(),
            )
    }

    /// Sidebar view-options entry: which sessions sort where, and which
    /// metadata each row carries. Its home is the titlebar row over the
    /// sidebar's right edge (reference layout); see
    /// [`Shell::sidebar_view_trigger_on_titlebar`] for when it drops beside
    /// the project filter instead. The card is right-aligned to the
    /// trigger's right edge — a trailing sidebar control opens leftward
    /// rather than out over the conversation.
    pub(super) fn render_sidebar_view_trigger(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view_focus = self.sidebar_view_trigger_focus.clone();
        let view_open = self.sidebar_view_menu.is_open();
        let view_trigger = div()
            .id("sidebar-view-options")
            .debug_selector(|| "sidebar-view-options".into())
            .role(gpui::Role::Button)
            .aria_label(t!("sidebar_spaces.spaces.view.aria_label"))
            .track_focus(&view_focus)
            .size(px(SIDEBAR_VIEW_TRIGGER_SIZE))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(8.0))
            .border_1()
            .border_color(theme.border.opacity(0.0))
            .in_focus(|el| el.border_color(theme.border_strong))
            .cursor_pointer()
            .text_color(theme.text_muted)
            .bg(if view_open {
                theme.glass_hover()
            } else {
                theme.glass_hover().opacity(0.0)
            })
            .hover(|el| el.bg(theme.glass_hover()))
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, _| {
                    window.prevent_default();
                    this.sidebar_view_menu.note_trigger_press();
                }),
            )
            .on_click(cx.listener(|this, _, window, cx| {
                if this.sidebar_view_menu.take_press_was_open() {
                    this.close_sidebar_view_menu(cx);
                } else {
                    this.open_sidebar_view_menu(window, cx);
                }
            }))
            // The button is the sidebar row's one tab stop, so it also opens
            // from the keyboard; the card takes focus and owns the rest.
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    if this.sidebar_view_menu.is_open() {
                        this.close_sidebar_view_menu(cx);
                    } else {
                        this.open_sidebar_view_menu(window, cx);
                    }
                }
            }))
            .tooltip(|_, cx| {
                cx.new(|_| SidebarTooltip(t!("sidebar_spaces.spaces.view.aria_label").into()))
                    .into()
            })
            .tooltip_show_delay(std::time::Duration::from_millis(350))
            .child(
                icon(icons::SORT)
                    .size(px(16.0))
                    .text_color(theme.text_muted),
            );
        let view_trigger = if self.sidebar_view_menu.get().is_some() {
            let closing = self.sidebar_view_menu.closing_since();
            let menu = self.render_sidebar_view_menu(theme, cx);
            view_trigger
                .relative()
                .child(popover::anchored_menu_below_end(
                    "sidebar-view-menu",
                    menu,
                    closing,
                ))
        } else {
            view_trigger
        };

        view_trigger.into_any_element()
    }

    /// The sidebar's space-filter row: current filter ("All projects" or the
    /// space's name) + chevron, the dropdown floating beneath while open.
    /// Sits OUTSIDE the sidebar's scroll region so the float never clips.
    /// The view options trigger lives on the titlebar row above the
    /// sidebar's right edge, or beside the filter where that row has no
    /// room; both cards float from their own trigger, and a press that found
    /// its card open closes it.
    pub(super) fn render_spaces_filter(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.spaces_menu.is_open();

        // The active filter's name: the picked project, else "All projects".
        let filter_label: SharedString = {
            let state = self.state.read(cx);
            self.settings
                .space_filter
                .clone()
                .filter(|id| state.space_row(id).is_some())
                .and_then(|id| state.space_row(&id).map(crate::space_labels::space_label))
                .unwrap_or_else(|| t!("sidebar_spaces.spaces.filter.all_projects").into())
        };

        let trigger = div()
            .id("spaces-filter")
            .role(gpui::Role::Button)
            .aria_label(t!("sidebar_spaces.spaces.filter.aria_label"))
            .flex_1()
            .min_w_0()
            .h(px(32.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .px(px(8.0))
            .rounded(px(8.0))
            .cursor_pointer()
            .text_color(theme.text_muted)
            .hover(|el| el.text_color(theme.text))
            .bg(if open {
                theme.glass_hover()
            } else {
                motion::hover_blend(
                    "spaces-filter",
                    theme.glass_hover().opacity(0.0),
                    theme.glass_hover(),
                )
            })
            .on_hover(motion::hover_listener("spaces-filter"))
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, _, _| this.spaces_menu.note_trigger_press()),
            )
            .on_click(cx.listener(|this, _, window, cx| {
                // A press that found the menu open closes it (the card's
                // mouse-down-out already began the close) — never reopen.
                if this.spaces_menu.take_press_was_open() {
                    this.close_spaces_menu(cx);
                } else {
                    this.open_spaces_menu(window, cx);
                }
            }))
            .child(
                icon(SPACES_FILTER_ICON)
                    .size(px(16.0))
                    .flex_none()
                    .text_color(theme.text_muted),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(crate::typography::ui_rems(13.0))
                    .child(filter_label),
            )
            .child(
                icon(icons::ALT_ARROW_DOWN)
                    .size(px(12.0))
                    .flex_none()
                    .text_color(theme.text_muted.opacity(SIDEBAR_CHEVRON_OPACITY)),
            );
        let trigger = if self.spaces_menu.get().is_some() {
            let closing = self.spaces_menu.closing_since();
            let menu = self.render_spaces_menu(theme, cx);
            trigger.relative().child(popover::anchored_menu_below(
                "spaces-filter-menu",
                menu,
                closing,
            ))
        } else {
            trigger
        };

        // The sidebar's top block (reference layout): the New chat row, then
        // the project filter as a full-width row with its chevron on the
        // right. The view-options trigger rides the titlebar row above the
        // sidebar's right edge while that keeps it clear of the window
        // controls; otherwise it stays beside the filter.
        let new_chat: SharedString = t!("sidebar_spaces.sidebar.new_chat").into();
        div()
            .flex_none()
            .flex()
            .flex_col()
            .px(px(Theme::SPACE_SM))
            .pt(px(8.0))
            .pb(px(6.0))
            .gap(px(4.0))
            .child(
                div()
                    .id("sidebar-new-chat")
                    .debug_selector(|| "sidebar-new-chat".into())
                    .h(px(32.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(8.0))
                    .rounded(px(8.0))
                    .cursor_pointer()
                    .text_color(theme.text)
                    .hover(|el| el.bg(theme.glass_hover()))
                    .on_click(cx.listener(|this, _, _, cx| this.open_new_session(cx)))
                    .child(
                        icon(icons::PLUS)
                            .size(px(16.0))
                            .flex_none()
                            .text_color(theme.text_muted),
                    )
                    .child(
                        div()
                            .text_size(crate::typography::ui_rems(13.0))
                            .child(new_chat),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .child(trigger)
                    .when(self.sidebar_view_trigger_in_filter_row(), |row| {
                        row.child(self.render_sidebar_view_trigger(theme, cx))
                    }),
            )
            .into_any_element()
    }

    /// The dropdown card: search on top, "All projects" + space rows (check on
    /// the active filter; right-click for rename/remove) + "New project…".
    fn render_spaces_menu(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let (search, active, focus, list_scroll) = {
            let Some(menu) = self.spaces_menu.get() else {
                return div().into_any_element();
            };
            (
                menu.search.clone(),
                menu.active,
                menu.focus.clone(),
                menu.list_scroll.clone(),
            )
        };
        let rows = self.spaces_menu_rows(cx);
        let filter = self.settings.space_filter.clone();
        let details: Vec<(SpacesMenuRow, SharedString)> = {
            let state = self.state.read(cx);
            rows.iter()
                .map(|row| match row {
                    SpacesMenuRow::All => (
                        row.clone(),
                        t!("sidebar_spaces.spaces.filter.all_projects").into(),
                    ),
                    SpacesMenuRow::Space(id) => match state.space_row(id) {
                        Some(space) => (row.clone(), crate::space_labels::space_label(space)),
                        None => (row.clone(), SharedString::from("?")),
                    },
                    SpacesMenuRow::AddSpace => (
                        row.clone(),
                        t!("sidebar_spaces.spaces.filter.new_project").into(),
                    ),
                })
                .collect()
        };

        let list = div()
            .id("spaces-menu-list")
            .flex()
            .flex_col()
            .gap(px(2.0))
            .max_h(px(SPACES_MENU_LIST_MAX_HEIGHT))
            .overflow_y_scroll()
            .track_scroll(&list_scroll)
            .children(details.into_iter().enumerate().map(|(ix, (row, label))| {
                let is_selected = match &row {
                    SpacesMenuRow::All => filter.is_none(),
                    SpacesMenuRow::Space(id) => filter.as_deref() == Some(id.as_str()),
                    SpacesMenuRow::AddSpace => false,
                };
                let leading = spaces_menu_row_icon(&row);
                let menu_space = match &row {
                    SpacesMenuRow::Space(id) if id != holt_proto::HOME_SPACE_ID => Some(id.clone()),
                    _ => None,
                };
                let activate = row.clone();
                popover::menu_row_nav(
                    theme,
                    is_selected,
                    ix == active,
                    format!("spaces-menu-row-{ix}"),
                )
                .group(format!("spaces-menu-row-group-{ix}"))
                .id(("spaces-menu-row", ix))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.activate_spaces_menu_row(activate.clone(), cx);
                }))
                .when_some(menu_space.clone(), |el, space_id| {
                    el.on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            this.space_menu.open((space_id.clone(), event.position));
                            cx.notify();
                        }),
                    )
                })
                .child(
                    icon(leading)
                        .size(px(15.0))
                        .flex_none()
                        .text_color(theme.text_muted.opacity(0.8)),
                )
                .child(div().flex_1().min_w_0().truncate().child(label))
                // Hover "..." at the row's right edge — the same context menu
                // the right-click opens, for pointers that never right-click.
                // Opacity (not mount/unmount) keeps the row's layout stable;
                // the click stops propagation so the row never activates.
                .when_some(menu_space, |el, space_id| {
                    el.child(
                        div()
                            .id(("spaces-menu-more", ix))
                            .debug_selector(move || format!("spaces-menu-more-{ix}"))
                            .opacity(0.0)
                            .group_hover(format!("spaces-menu-row-group-{ix}"), |s| s.opacity(1.0))
                            .flex_none()
                            .size(px(16.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.element_hover))
                            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                                cx.stop_propagation();
                                let gpui::ClickEvent::Mouse(click) = event else {
                                    return;
                                };
                                this.space_menu.open((space_id.clone(), click.up.position));
                                cx.notify();
                            }))
                            .child(
                                icon(icons::MENU_DOTS)
                                    .size(px(12.0))
                                    .text_color(theme.text_muted),
                            ),
                    )
                })
                // No check glyph — the selected row's wash (menu_row's
                // active styling) is the selection signal.
            }));

        popover::popover_card(theme)
            // Match the trigger row as the sidebar is resized. Both live
            // inside the same SPACE_SM horizontal gutters.
            .w(px(self.settings.sidebar_width - 2.0 * Theme::SPACE_SM))
            .track_focus(&focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                this.spaces_menu_key(event, cx)
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.close_spaces_menu(cx);
            }))
            .flex()
            .flex_col()
            .child(popover::search_input_frame(
                theme,
                search.into_any_element(),
            ))
            .child(list)
            .into_any_element()
    }

    // ---- sidebar view options ----

    /// Open the view-options card, parking the keyboard cursor on the standing
    /// grouping row.
    fn open_sidebar_view_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The trigger row hosts two cards — only one may float beneath it.
        self.close_spaces_menu(cx);
        let active = SIDEBAR_VIEW_ROWS
            .iter()
            .position(|row| {
                matches!(row, SidebarViewRow::Organization(organization) if *organization == self.settings.sidebar_organization)
            })
            .unwrap_or(0);
        let focus = cx.focus_handle();
        self.sidebar_view_menu.open(SidebarViewMenu {
            active,
            focus: focus.clone(),
        });
        window.focus(&focus, cx);
        cx.notify();
    }

    /// Close the view-options card through the exit animation (no-op when it
    /// isn't open).
    fn close_sidebar_view_menu(&mut self, cx: &mut Context<Self>) {
        if self.sidebar_view_menu.begin_close() {
            popover::reap_popup(cx, |shell: &mut Self| &mut shell.sidebar_view_menu);
            cx.notify();
        }
    }

    /// Whether a row reads as chosen: the standing grouping or sort.
    fn sidebar_view_row_selected(&self, row: SidebarViewRow) -> bool {
        match row {
            SidebarViewRow::Organization(organization) => {
                organization == self.settings.sidebar_organization
            }
            SidebarViewRow::Sort(sort) => sort == self.settings.sidebar_sort,
        }
    }

    /// Apply a single-choice grouping or sort row, closing onto the rearranged
    /// list.
    fn activate_sidebar_view_menu_row(&mut self, row: SidebarViewRow, cx: &mut Context<Self>) {
        match row {
            SidebarViewRow::Organization(organization) => {
                self.settings.sidebar_organization = organization;
                self.sidebar_drag = None;
                self.schedule_save(cx);
                self.close_sidebar_view_menu(cx);
            }
            SidebarViewRow::Sort(sort) => {
                // A first Manual pick starts from the list as it stands, so
                // switching to it never jumps rows around.
                if sort == SidebarSort::Manual && self.settings.sidebar_order.is_empty() {
                    self.settings.sidebar_order = self.sidebar_order_for(None, cx);
                }
                self.settings.sidebar_sort = sort;
                self.schedule_save(cx);
                self.close_sidebar_view_menu(cx);
            }
        }
        cx.notify();
    }

    /// Card keys: ↑↓ navigate, ⏎ activates the highlighted row, esc closes.
    fn sidebar_view_menu_key(&mut self, event: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        // The card stays mounted (and focused) through its exit animation —
        // keys must not drive a dying card.
        if !self.sidebar_view_menu.is_open() {
            return;
        }
        let key = popover::classify_key(
            event.keystroke.key.as_str(),
            event.keystroke.modifiers.platform,
            event.keystroke.modifiers.control,
        );
        match key {
            popover::MenuKey::Escape => self.close_sidebar_view_menu(cx),
            popover::MenuKey::Up | popover::MenuKey::Down => {
                let delta = if key == popover::MenuKey::Up { -1 } else { 1 };
                if let Some(menu) = self.sidebar_view_menu.open_mut() {
                    menu.active =
                        popover::menu_step(Some(menu.active), SIDEBAR_VIEW_ROWS.len(), delta)
                            .unwrap_or(0);
                }
                cx.notify();
            }
            popover::MenuKey::Enter | popover::MenuKey::ModEnter => {
                let row = self
                    .sidebar_view_menu
                    .get()
                    .map(|menu| SIDEBAR_VIEW_ROWS[menu.active]);
                if let Some(row) = row {
                    self.activate_sidebar_view_menu_row(row, cx);
                }
            }
            popover::MenuKey::Backspace | popover::MenuKey::Other => {}
        }
    }

    /// The view-options card: Group by and Sort, each under a menu heading.
    fn render_sidebar_view_menu(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let Some((active, focus)) = self
            .sidebar_view_menu
            .get()
            .map(|menu| (menu.active, menu.focus.clone()))
        else {
            return div().into_any_element();
        };

        let mut rows: Vec<AnyElement> = Vec::with_capacity(SIDEBAR_VIEW_ROWS.len() + 3);
        for (ix, row) in SIDEBAR_VIEW_ROWS.into_iter().enumerate() {
            if ix == 0 {
                rows.push(
                    popover::menu_heading(theme, &t!("sidebar_spaces.spaces.view.group_by"))
                        .into_any_element(),
                );
            } else if ix == SIDEBAR_VIEW_SORT_START {
                rows.push(popover::menu_separator().into_any_element());
                rows.push(
                    popover::menu_heading(theme, &t!("sidebar_spaces.spaces.view.sort"))
                        .into_any_element(),
                );
            }
            let selected = self.sidebar_view_row_selected(row);
            let label: SharedString = match row {
                SidebarViewRow::Organization(SidebarOrganization::ByProject) => {
                    t!("sidebar_spaces.spaces.view.project").into()
                }
                SidebarViewRow::Organization(SidebarOrganization::ByTimeline) => {
                    t!("sidebar_spaces.spaces.view.timeline").into()
                }
                SidebarViewRow::Organization(SidebarOrganization::ByAttention) => {
                    t!("sidebar_spaces.spaces.view.attention").into()
                }
                SidebarViewRow::Organization(_) => {
                    unreachable!("legacy organizations normalize on load")
                }
                SidebarViewRow::Sort(SidebarSort::LastUpdated) => {
                    t!("sidebar_spaces.spaces.view.last_updated").into()
                }
                SidebarViewRow::Sort(SidebarSort::Created) => {
                    t!("sidebar_spaces.spaces.view.created").into()
                }
                SidebarViewRow::Sort(SidebarSort::Manual) => {
                    t!("sidebar_spaces.spaces.view.manual").into()
                }
            };
            rows.push(
                popover::menu_row_nav(
                    theme,
                    selected,
                    ix == active,
                    format!("sidebar-view-row-{ix}"),
                )
                .id(("sidebar-view-row", ix))
                .debug_selector(move || format!("sidebar-view-row-{ix}"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.activate_sidebar_view_menu_row(row, cx);
                }))
                .child(div().flex_1().min_w_0().truncate().child(label))
                .when(selected, |row| {
                    row.child(
                        icon(icons::CHECK)
                            .size(px(14.0))
                            .text_color(theme.text_muted),
                    )
                })
                .into_any_element(),
            );
        }

        popover::popover_card(theme)
            .w(px(200.0))
            .track_focus(&focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                this.sidebar_view_menu_key(event, cx)
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.close_sidebar_view_menu(cx);
            }))
            .child(div().flex().flex_col().gap(px(2.0)).children(rows))
            .into_any_element()
    }

    fn sidebar_chat_groups(&self, filter: Option<&str>, cx: &App) -> ChatGroups {
        let now = Utc::now();
        let state = self.state.read(cx);
        let mut chats: SidebarChatRows = state
            .sidebar_chats(now, filter)
            .into_iter()
            .map(|(status, chat)| (status, chat.clone()))
            .collect();
        let manual = manual_ranks(&self.settings.sidebar_order);
        chats.sort_by(|left, right| {
            compare_sidebar_chats(self.settings.sidebar_sort, &manual, &left.1, &right.1)
        });
        let space_ranks: std::collections::HashMap<&str, usize> = state
            .spaces_sorted()
            .iter()
            .enumerate()
            .map(|(ix, space)| (space.id.as_str(), ix))
            .collect();
        group_sidebar_chats(chats, self.settings.sidebar_organization, now, &space_ranks)
    }

    /// Flat top-to-bottom chat ids exactly as [`Self::render_active_rows`]
    /// draws them between disclosure animations — the user's sort and the
    /// large-project preview applied. Jump shortcuts and session cycling read
    /// THIS order (not the raw recency list) so keyboard order never drifts
    /// from the screen.
    pub(super) fn sidebar_visible_order(&self, cx: &Context<Self>) -> Vec<String> {
        let collapsed_groups = &self.sidebar_collapsed_groups;
        let expanded_projects = &self.sidebar_expanded_projects;
        self.sidebar_chat_groups(self.settings.space_filter.as_deref(), cx)
            .into_iter()
            .flat_map(|(group, rows)| {
                let row_count = match group.as_ref() {
                    Some(group) if collapsed_groups.contains(&group.collapse_key()) => 0,
                    _ => sidebar_group_resting_row_count(
                        group.as_ref(),
                        rows.len(),
                        expanded_projects,
                    ),
                };
                rows.into_iter().take(row_count).map(|(_, chat)| chat.id)
            })
            .collect()
    }

    /// A session opened from outside the sidebar (notification, history,
    /// palette) must land visible: un-collapse its project header, and lift
    /// the folded preview when its row sits past the first five.
    pub(super) fn reveal_chat_in_sidebar(&mut self, chat_id: &str, cx: &mut Context<Self>) {
        let filter = self.settings.space_filter.clone();
        for (group, rows) in self.sidebar_chat_groups(filter.as_deref(), cx) {
            let Some(SidebarGroup::Project(space_id)) = group else {
                continue;
            };
            let Some(index) = rows.iter().position(|(_, chat)| chat.id == chat_id) else {
                continue;
            };
            let mut changed = self
                .sidebar_collapsed_groups
                .remove(&format!("list:{space_id}"));
            if rows.len() > SIDEBAR_PROJECT_EXPAND_THRESHOLD
                && index >= SIDEBAR_PROJECT_PREVIEW_ROWS
            {
                changed |= self.sidebar_expanded_projects.insert(space_id);
            }
            if changed {
                self.schedule_save(cx);
            }
            return;
        }
    }

    /// Every chat id under an explicit space filter, including rows hidden by
    /// a disclosure. `None` is every space, the list a manual reorder is
    /// stored against.
    pub(super) fn sidebar_order_for(&self, filter: Option<&str>, cx: &App) -> Vec<String> {
        self.sidebar_chat_groups(filter, cx)
            .into_iter()
            .flat_map(|(_, rows)| rows)
            .map(|(_, chat)| chat.id)
            .collect()
    }

    /// Every id in one chat's group in the current sort, including rows hidden
    /// by a disclosure. Drag geometry only holds rendered rows, so a drop reads
    /// this complete sequence instead of assigning ranks to just the preview.
    pub(super) fn sidebar_group_order(&self, chat_id: &str, cx: &App) -> Option<Vec<String>> {
        self.sidebar_chat_groups(self.settings.space_filter.as_deref(), cx)
            .into_iter()
            .find(|(_, rows)| rows.iter().any(|(_, chat)| chat.id == chat_id))
            .map(|(_, rows)| rows.into_iter().map(|(_, chat)| chat.id).collect())
    }

    /// The sidebar's Sessions list: every session (idle included) of the
    /// filter space — or all spaces under "All" — sorted and grouped by the
    /// selected view. Rows are keyed for the FLIP resort glide.
    pub(super) fn render_active_rows(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Vec<(String, f32, AnyElement)> {
        let now = Utc::now();
        let filter = self.settings.space_filter.clone();
        let groups = self.sidebar_chat_groups(filter.as_deref(), cx);
        let organization = self.settings.sidebar_organization;
        let row_height = self.sidebar_row_height();

        let selected = self.state.read(cx).selected_chat.clone();
        // Re-checked at render so the chips drop the FRAME a popover opens,
        // not on the next modifier event — the jumps are suppressed under it.
        let jump_hints = self.jump_hints && !self.overlay_owns_keyboard(cx);
        let keymap = self.settings.keymap.clone();
        // Flat top-to-bottom slot across groups: the same order
        // `sidebar_visible_order` hands the jump shortcuts and cycling, so a
        // chip always names the key that opens its row.
        let mut slot = 0usize;
        let mut rendered = Vec::new();
        // Drag geometry: each visible row's content y (from the list's top
        // inset) and the visible span of its group — the drop math reads it
        // instead of assuming a flat list, since group chrome offsets the
        // rows and a pointer must not target another project.
        let mut drag_cursor = SIDEBAR_LIST_TOP_INSET;
        let mut drag_geometry: Vec<SidebarDragRow> = Vec::new();
        for (group, chats) in groups {
            let total_row_count = chats.len();
            let resting_row_count = sidebar_group_resting_row_count(
                group.as_ref(),
                total_row_count,
                &self.sidebar_expanded_projects,
            );
            let project_key = match &group {
                Some(SidebarGroup::Project(id)) => Some(id.clone()),
                _ => None,
            };
            let project_expanded = project_key
                .as_ref()
                .map(|id| self.sidebar_expanded_projects.contains(id));
            let motion_key = group
                .as_ref()
                .map(|group| format!("group:{}", group.collapse_key()));
            let has_session_toggle =
                sidebar_group_has_session_toggle(group.as_ref(), total_row_count);
            let animating = motion_key
                .as_ref()
                .and_then(|key| self.sidebar_disclosure_motion.get(key))
                .is_some_and(|motion| motion.animating());
            // A disclosure clips a full list while it moves; truncating first
            // would animate toward a blank tail instead.
            let rendered_row_count = if animating {
                total_row_count
            } else {
                resting_row_count
            };
            let is_project = matches!(&group, Some(SidebarGroup::Project(_)));
            let nested = is_project;
            let rows: Vec<ActiveChatRow> = {
                let state = self.state.read(cx);
                chats
                    .into_iter()
                    .take(rendered_row_count)
                    .map(|(status, chat)| {
                        let folder = match state.space_for_chat(&chat) {
                            Some(space) => crate::space_labels::space_label(space).to_string(),
                            None => "?".to_string(),
                        };
                        let change_request = if self.settings.sidebar_show_pull_request {
                            state.change_request_for_chat(&chat).cloned()
                        } else {
                            None
                        };
                        ActiveChatRow {
                            status,
                            chat,
                            folder,
                            change_request,
                        }
                    })
                    .collect()
            };
            let mut rendered_rows = Vec::with_capacity(rows.len());
            let mut row_ids: Vec<(String, bool)> = Vec::with_capacity(rows.len());
            for row in rows {
                let ActiveChatRow {
                    status,
                    chat,
                    folder,
                    change_request,
                } = row;
                let recency = sidebar_recency(&chat);
                let time_label: SharedString = match organization {
                    SidebarOrganization::ByTimeline => format_timeline_timestamp(
                        recency.with_timezone(&Local),
                        now.with_timezone(&Local).date_naive(),
                    )
                    .into(),
                    SidebarOrganization::ByAttention => {
                        format_attention_timestamp(recency, now, status).into()
                    }
                    _ => format_time_ago(recency, now).into(),
                };
                let is_selected = selected.as_deref() == Some(chat.id.as_str());
                let provider = chat.config.as_ref().map(|c| c.provider.clone());
                let height = row_height;
                // Only rows a jump slot can reach wear a chip; row 10 onward
                // keeps its time-ago.
                let jump_label: Option<SharedString> = if jump_hints {
                    let combo = keymap.get(ShortcutId::JumpSession(slot));
                    (slot < JUMP_SLOTS && !combo.is_empty()).then(|| badge_combo(combo).into())
                } else {
                    None
                };
                slot += 1;
                let routine_runs = chat
                    .routine_run
                    .as_ref()
                    .map(|marker| self.state.read(cx).routine_run_count(&marker.routine_id));
                let element =
                    self.render_chat_row(
                        chat.id.clone(),
                        transcript::single_line(&chat.title.clone().unwrap_or_else(|| {
                            t!("sidebar_spaces.spaces.rows.new_session").into()
                        }))
                        .into(),
                        time_label,
                        folder.into(),
                        change_request,
                        provider,
                        status,
                        is_selected,
                        chat.pinned,
                        jump_label,
                        routine_runs,
                        organization,
                        nested,
                        theme,
                        cx,
                    );
                rendered_rows.push((format!("c:{}", chat.id), height, element));
                row_ids.push((chat.id.clone(), chat.pinned));
            }

            let Some(group) = group else {
                let group_top = drag_cursor;
                let group_bottom = group_top
                    + row_ids.len() as f32 * row_height
                    + row_ids.len().saturating_sub(1) as f32 * SIDEBAR_LIST_GAP;
                for (id, _) in &row_ids {
                    drag_geometry.push(SidebarDragRow {
                        chat_id: id.clone(),
                        top: drag_cursor,
                        group: None,
                        group_top,
                        group_bottom,
                    });
                    drag_cursor += row_height + SIDEBAR_LIST_GAP;
                }
                rendered.extend(rendered_rows);
                continue;
            };
            let collapse_key = group.collapse_key();
            let motion_key = format!("group:{collapse_key}");
            let collapsed = self.sidebar_collapsed_groups.contains(&collapse_key);
            let body_height =
                sidebar_group_body_height(resting_row_count, row_height, has_session_toggle);
            let content_height =
                sidebar_group_body_height(rendered_row_count, row_height, has_session_toggle);
            let session_toggle = has_session_toggle.then(|| {
                let expanded = project_expanded == Some(true);
                let hidden_count = total_row_count.saturating_sub(SIDEBAR_PROJECT_PREVIEW_ROWS);
                let label: SharedString = if expanded {
                    t!("sidebar_spaces.sidebar.show_less").into()
                } else {
                    t!("sidebar_spaces.sidebar.show_more", count = hidden_count).into()
                };
                let toggle_id = collapse_key.clone();
                let toggle_key = project_key.clone().unwrap_or_default();
                let toggle_motion_key = motion_key.clone();
                let preview_height =
                    sidebar_group_body_height(SIDEBAR_PROJECT_PREVIEW_ROWS, row_height, true);
                let full_height = sidebar_group_body_height(total_row_count, row_height, true);
                div()
                    .id(SharedString::from(format!(
                        "sidebar-session-toggle-{toggle_id}"
                    )))
                    .debug_selector(move || format!("sidebar-session-toggle-{toggle_id}"))
                    .h(px(SIDEBAR_SESSION_TOGGLE_HEIGHT))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(4.0))
                    .px(px(Theme::SPACE_SM))
                    .rounded(px(Theme::CONTROL_RADIUS))
                    .cursor_pointer()
                    .text_size(crate::typography::ui_rems(12.0))
                    .text_color(theme.text_faint)
                    .hover(|el| el.bg(crate::theme::ink(0.04)).text_color(theme.text_muted))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.begin_sidebar_disclosure_motion(
                            &toggle_motion_key,
                            if expanded {
                                full_height
                            } else {
                                preview_height
                            },
                            if expanded {
                                preview_height
                            } else {
                                full_height
                            },
                        );
                        if expanded {
                            this.sidebar_expanded_projects.remove(&toggle_key);
                        } else {
                            this.sidebar_expanded_projects.insert(toggle_key.clone());
                        }
                        this.schedule_save(cx);
                        cx.notify();
                    }))
                    .child(
                        icon(if expanded {
                            icons::ALT_ARROW_UP
                        } else {
                            icons::ALT_ARROW_DOWN
                        })
                        .size(px(12.0)),
                    )
                    .child(label)
            });
            let body = div()
                .w_full()
                .flex()
                .flex_col()
                .pt(px(SIDEBAR_DISCLOSURE_BODY_INSET))
                .gap(px(SIDEBAR_LIST_GAP))
                .children(rendered_rows.into_iter().map(|(_, _, row)| row))
                .children(session_toggle);
            // Project groups keep this body under a folder header; timeline
            // and attention groups do not, and their rows are not indented.
            let project_tree_guide = is_project;
            // Project headers lead with a folder — dashed for the Home
            // space, which is not a project — and offer a new-session button;
            // timeline and attention headers are just a label.
            let (label, project_id, header_icon): (
                SharedString,
                Option<String>,
                Option<&'static str>,
            ) = match &group {
                SidebarGroup::Project(id) => {
                    let state = self.state.read(cx);
                    let label = match state.space_row(id) {
                        Some(space) => crate::space_labels::space_label(space),
                        // A dangling id: the same placeholder its rows wear.
                        None => SharedString::from("?"),
                    };
                    (
                        label,
                        (id != "unknown").then(|| id.clone()),
                        Some(crate::space_labels::space_icon(id)),
                    )
                }
                SidebarGroup::Timeline(bucket) => (bucket.label(), None, None),
                SidebarGroup::Attention(bucket) => (bucket.label(), None, None),
            };
            let leading = header_icon.map(|path| {
                div()
                    .flex_none()
                    .size(px(16.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(path).size(px(16.0)).text_color(theme.text_muted))
                    .into_any_element()
            });
            let toggle_key = collapse_key.clone();
            let toggle_motion_key = motion_key.clone();
            // The header's hover swap is scoped to this group; the plus
            // replaces the chevron and starts a session in the space. The
            // dangling-id fallback ("unknown") has no space to target.
            let hover_group = SharedString::from(format!("group-header-{collapse_key}"));
            let menu_space = project_id
                .as_ref()
                .filter(|id| id.as_str() != holt_proto::HOME_SPACE_ID)
                .cloned();
            let plus = project_id.map(|space_id| {
                let selector_key = space_id.clone();
                div()
                    .id(SharedString::from(format!(
                        "group-new-session-{collapse_key}"
                    )))
                    .debug_selector(move || format!("group-new-session-{selector_key}"))
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(5.0))
                    .cursor_pointer()
                    .opacity(0.0)
                    .group_hover(hover_group.clone(), |el| el.opacity(1.0))
                    .hover(|el| el.bg(crate::theme::wash(0.12)))
                    .tooltip(|_, cx| {
                        cx.new(|_| {
                            crate::popover::TextTooltip(
                                t!("sidebar_spaces.spaces.rows.new_session").into(),
                            )
                        })
                        .into()
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.new_session_in_space(space_id.clone(), cx);
                    }))
                    .child(
                        icon(icons::PLUS)
                            .size(px(12.0))
                            .text_color(theme.text_muted),
                    )
                    .into_any_element()
            });
            let disclosure_motion = self
                .sidebar_disclosure_motion
                .get(&motion_key)
                .copied()
                .filter(|motion| motion.animating());
            let header = sidebar_disclosure_header(
                theme,
                label,
                leading,
                hover_group,
                plus,
                sidebar_disclosure_chevron(theme, collapsed, disclosure_motion, &motion_key),
            )
            .id(SharedString::from(format!("sidebar-group-{collapse_key}")))
            .debug_selector({
                let selector_key = collapse_key.clone();
                move || format!("sidebar-group-{selector_key}")
            })
            .when_some(menu_space, |el, space_id| {
                el.on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                        this.space_menu.open((space_id.clone(), event.position));
                        cx.notify();
                    }),
                )
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                let was_open = !this.sidebar_collapsed_groups.contains(&toggle_key);
                this.begin_sidebar_disclosure_motion(
                    &toggle_motion_key,
                    if was_open { body_height } else { 0.0 },
                    if was_open { 0.0 } else { body_height },
                );
                if was_open {
                    this.sidebar_collapsed_groups.insert(toggle_key.clone());
                } else {
                    this.sidebar_collapsed_groups.remove(&toggle_key);
                }
                this.schedule_save(cx);
                cx.notify();
            }));
            let body = body.into_any_element();
            let target_body_height = if collapsed { 0.0 } else { body_height };
            let body = self.render_sidebar_disclosure_body(
                &motion_key,
                target_body_height,
                content_height,
                body,
            );
            let height = SIDEBAR_DISCLOSURE_SECTION_HEIGHT + target_body_height;
            if !collapsed {
                // Rows sit under the group's header, offset by its chrome.
                // The group's span is the visible section (header through
                // the last row or the fold row), so hit testing can tell a
                // pointer over another project from one over this one.
                let group_top = drag_cursor;
                let group_bottom = drag_cursor + height;
                let mut row_y = group_top
                    + SIDEBAR_SECTION_GAP
                    + SIDEBAR_DISCLOSURE_HEADER_HEIGHT
                    + SIDEBAR_DISCLOSURE_BODY_INSET;
                for (id, _) in row_ids.iter().take(resting_row_count) {
                    drag_geometry.push(SidebarDragRow {
                        chat_id: id.clone(),
                        top: row_y,
                        group: Some(collapse_key.clone()),
                        group_top,
                        group_bottom,
                    });
                    row_y += row_height + SIDEBAR_LIST_GAP;
                }
            }
            drag_cursor += height + SIDEBAR_LIST_GAP;
            let guide_motion = disclosure_motion.filter(|_| !motion::reduced_motion(cx));
            let guide = (project_tree_guide
                && rendered_row_count > 0
                && (!collapsed || guide_motion.is_some()))
            .then(|| {
                sidebar_project_tree_guide(
                    theme,
                    &collapse_key,
                    rendered_row_count,
                    row_height,
                    target_body_height,
                    content_height,
                    guide_motion,
                )
            })
            .flatten();
            let element = div()
                .relative()
                .w_full()
                .flex()
                .flex_col()
                .pt(px(SIDEBAR_SECTION_GAP))
                .child(header)
                .child(body)
                .when_some(guide, |group, guide| group.child(guide))
                .into_any_element();
            rendered.push((format!("g:{collapse_key}"), height, element));
        }
        self.sidebar_drag_geometry = Some(std::rc::Rc::new(drag_geometry));
        rendered
    }

    // ---- add-space flow (the ⌘K palette) ----

    pub(super) fn open_add_space(&mut self, cx: &mut Context<Self>) {
        // "PaletteSearch" context: navigation keys stay unbound so ↑↓/←/→/⏎
        // bubble to the palette frame (`add_space_key`) instead of moving the
        // text caret — Enter and ⌘Enter are both handled there.
        let search = cx.new(|cx| {
            ComposerInput::with_context(
                t!("sidebar_spaces.add_space.search_placeholder"),
                "PaletteSearch",
                cx,
            )
        });
        let search_events = cx.subscribe(&search, |this: &mut Shell, _, event, cx| {
            if matches!(event, ComposerInputEvent::Edited) {
                // Typing `/` after a query that names a folder descends into
                // it — the query reads as a path segment, so the slash IS the
                // pick (shell-style). Otherwise the slash stays in the query
                // (it matches nothing, which is honest feedback).
                if this.add_space_slash_descend(cx) {
                    return;
                }
                if let Some(flow) = this.add_space.as_mut() {
                    flow.active = 0;
                }
                cx.notify();
            }
        });
        self.add_space = Some(AddSpaceFlow {
            search,
            browser: Loadable::Idle,
            drives: Loadable::Idle,
            browser_path: None,
            home: None,
            browser_repo: false,
            active: 0,
            submit_busy: false,
            error: None,
            focus: cx.focus_handle(),
            list_scroll: gpui::ScrollHandle::new(),
            focus_pending: true,
            load_task: None,
            drives_task: None,
            submit_task: None,
            _search_events: search_events,
        });
        self.load_space_folders(None, cx);
        self.load_space_drives(cx);
        cx.notify();
    }

    /// Locations-rail click: rebrowse at a drive's mount point (or home).
    /// Same reset as descending — the query clears, the repo seed resets.
    fn add_space_goto_location(&mut self, path: Option<String>, cx: &mut Context<Self>) {
        let Some(flow) = self.add_space.as_mut() else {
            return;
        };
        // Already standing on that root — a no-op beats a reload flash.
        if flow.browser.ready().is_some_and(|l| match &path {
            Some(p) => l.path == *p,
            None => flow.home.as_deref() == Some(l.path.as_str()),
        }) {
            return;
        }
        flow.browser_repo = false;
        let search = flow.search.clone();
        search.update(cx, |input, cx| input.set_text("", cx));
        self.load_space_folders(path, cx);
    }

    /// ListDrives on the local engine. Failures stay silent — the section
    /// just shows Home; the folder browser's own error row already covers
    /// "the engine didn't respond".
    fn load_space_drives(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let Some(flow) = self.add_space.as_mut() else {
            return;
        };
        flow.drives = Loadable::Loading;
        flow.drives_task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::LIST_DRIVES, serde_json::json!({}))
                .await;
            this.update(cx, |shell, cx| {
                if let Some(flow) = shell.add_space.as_mut() {
                    flow.drives = match result {
                        Ok(value) => match serde_json::from_value::<DriveListing>(value) {
                            Ok(listing) => Loadable::Ready(listing.drives),
                            Err(err) => Loadable::Error(err.to_string()),
                        },
                        Err(err) => Loadable::Error(err.to_string()),
                    };
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// The current listing's folder rows filtered by the search query
    /// (prefix matches first — `popover::filter_indices`).
    fn add_space_filtered(&self, cx: &App) -> Vec<holt_proto::FolderEntry> {
        let Some(flow) = self.add_space.as_ref() else {
            return Vec::new();
        };
        let Some(listing) = flow.browser.ready() else {
            return Vec::new();
        };
        let dirs = browser_rows(listing);
        let query = flow.search.read(cx).text().to_string();
        let names: Vec<&str> = dirs.iter().map(|e| e.name.as_str()).collect();
        popover::filter_indices(&query, &names)
            .into_iter()
            .map(|ix| dirs[ix].clone())
            .collect()
    }

    /// Descend into the highlighted (filtered) folder; clears the query.
    /// A path-shaped query with no matching rows browses the typed path
    /// instead — `/disk2⏎` must work, not sit on "No folders match" (an
    /// absolute query can never match a folder name anyway).
    fn add_space_open_active(&mut self, cx: &mut Context<Self>) {
        let rows = self.add_space_filtered(cx);
        let Some(flow) = self.add_space.as_ref() else {
            return;
        };
        if rows.is_empty() {
            let text = flow.search.read(cx).text().to_string();
            if (text.starts_with('/') || text.starts_with('~'))
                && let Some(target) = crate::pickers::typed_path_target(&text, flow.home.as_deref())
            {
                self.add_space_descend(target, false, cx);
            }
            return;
        }
        let Some(listing) = flow.browser.ready() else {
            return;
        };
        let Some(entry) = rows.get(flow.active) else {
            return;
        };
        let full = crate::pickers::child_path(&listing.path, &entry.name);
        let is_repo = entry.is_repo;
        let search = flow.search.clone();
        if let Some(flow) = self.add_space.as_mut() {
            flow.browser_repo = is_repo;
        }
        search.update(cx, |input, cx| input.set_text("", cx));
        self.load_space_folders(Some(full), cx);
    }

    /// Slash-descend: when the query ends in `/` and the part before it names
    /// a folder of the current listing (exact name — matching casing wins
    /// over a case-colliding sibling — else a unique prefix), descend into it
    /// as though it were picked. Returns whether it fired —
    /// descending clears the query, so the caller must not keep acting on the
    /// old text.
    fn add_space_slash_descend(&mut self, cx: &mut Context<Self>) -> bool {
        // A typed PATH jump: an absolute (`/disk2/`) or home-relative (`~/x/`)
        // query browses that path directly — mounts at unconventional roots
        // (and anywhere else) are reachable without a Locations row. Same
        // trailing-`/` trigger as the folder-name descend below.
        {
            let Some(flow) = self.add_space.as_ref() else {
                return false;
            };
            let text = flow.search.read(cx).text().to_string();
            if text.ends_with('/') && (text.starts_with('/') || text.starts_with('~')) {
                let target = crate::pickers::typed_path_target(&text, flow.home.as_deref());
                let Some(target) = target else {
                    // Path-shaped but unresolvable (`~/…` before home is
                    // known) — leave the query alone.
                    return false;
                };
                self.add_space_descend(target, false, cx);
                return true;
            }
        }
        let target = {
            let Some(flow) = self.add_space.as_ref() else {
                return false;
            };
            let text = flow.search.read(cx).text().to_string();
            let Some(query) = text.strip_suffix('/') else {
                return false;
            };
            if query.is_empty() || query.contains('/') {
                return false;
            }
            let Some(listing) = flow.browser.ready() else {
                return false;
            };
            let dirs = browser_rows(listing);
            let names: Vec<&str> = dirs.iter().map(|e| e.name.as_str()).collect();
            crate::pickers::segment_target(&names, query).map(|ix| {
                (
                    crate::pickers::child_path(&listing.path, &dirs[ix].name),
                    dirs[ix].is_repo,
                )
            })
        };
        let Some((full, is_repo)) = target else {
            return false;
        };
        self.add_space_descend(full, is_repo, cx);
        true
    }

    /// The tab-completion target: the highlighted row when the query prefixes
    /// its name, else the first prefix match (filtering ranks those first).
    /// `(full name, remaining suffix)`; `None` on an empty query or when the
    /// match is already complete.
    fn add_space_completion(&self, cx: &App) -> Option<(String, String)> {
        let flow = self.add_space.as_ref()?;
        let query = flow.search.read(cx).text().to_string();
        if query.is_empty() {
            return None;
        }
        let rows = self.add_space_filtered(cx);
        let entry = rows
            .get(flow.active)
            .filter(|e| completion_prefix_len(&e.name, &query).is_some())
            .or_else(|| {
                rows.iter()
                    .find(|e| completion_prefix_len(&e.name, &query).is_some())
            })?;
        let len = completion_prefix_len(&entry.name, &query)?;
        if len >= entry.name.len() {
            return None;
        }
        Some((entry.name.clone(), entry.name[len..].to_string()))
    }

    /// ⇥: accept the completion — the query becomes the full folder name
    /// (the ghost the input was previewing). Descending stays on `/`/⏎.
    fn add_space_accept_completion(&mut self, cx: &mut Context<Self>) {
        let Some((name, _)) = self.add_space_completion(cx) else {
            return;
        };
        if let Some(flow) = self.add_space.as_ref() {
            let search = flow.search.clone();
            search.update(cx, |input, cx| input.set_text(name, cx));
        }
    }

    /// Descend into a specific folder row (mouse path); clears the query.
    fn add_space_descend(&mut self, full: String, is_repo: bool, cx: &mut Context<Self>) {
        let Some(flow) = self.add_space.as_mut() else {
            return;
        };
        flow.browser_repo = is_repo;
        let search = flow.search.clone();
        search.update(cx, |input, cx| input.set_text("", cx));
        self.load_space_folders(Some(full), cx);
    }

    /// ListFolders on the local engine.
    pub(super) fn load_space_folders(&mut self, path: Option<String>, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let Some(flow) = self.add_space.as_mut() else {
            return;
        };
        let went_home = path.is_none();
        flow.browser_path = path.clone();
        flow.browser = Loadable::Loading;
        flow.active = 0;
        flow.list_scroll.set_offset(gpui::Point::default());
        flow.load_task = Some(cx.spawn(async move |this, cx| {
            let mut params = serde_json::Map::new();
            if let Some(p) = &path {
                params.insert("path".into(), serde_json::Value::String(p.clone()));
            }
            let result = engine
                .client()
                .call(methods::LIST_FOLDERS, serde_json::Value::Object(params))
                .await;
            this.update(cx, |shell, cx| {
                if let Some(flow) = shell.add_space.as_mut() {
                    flow.browser = match result {
                        Ok(value) => match serde_json::from_value::<FolderListing>(value) {
                            Ok(listing) => {
                                // A pathless browse resolved home — remember it
                                // so the breadcrumbs can fold it into the
                                // home crumb.
                                if went_home {
                                    flow.home = Some(listing.path.clone());
                                }
                                Loadable::Ready(listing)
                            }
                            Err(err) => Loadable::Error(err.to_string()),
                        },
                        Err(err) => Loadable::Error(folder_browse_error(&err)),
                    };
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Create the space for the browser's current folder.
    fn submit_add_space(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let device_id = self
            .state
            .read(cx)
            .local_device_id
            .clone()
            .unwrap_or_else(|| "local".to_string());
        let Some(flow) = self.add_space.as_ref() else {
            return;
        };
        if flow.submit_busy {
            return;
        }
        let Some(listing) = flow.browser.ready() else {
            return;
        };
        let path = listing.path.clone();
        let git_detected = flow.browser_repo;
        // The same folder already has a space → just switch to it. The
        // engine dedupes this case too (a createSpace for a duplicate pair
        // no-ops), so creating would leave the minted id dangling.
        if let Some(existing) = self
            .state
            .read(cx)
            .spaces
            .iter()
            .find(|s| s.device_id == device_id && s.path == path)
            .map(|s| s.id.clone())
        {
            self.add_space = None;
            self.land_in_space(existing, cx);
            return;
        }
        let Some(flow) = self.add_space.as_mut() else {
            return;
        };
        flow.submit_busy = true;
        flow.error = None;
        let space_id = uuid::Uuid::new_v4().to_string();
        // Optimistic echo: the watch frame carrying the real row replaces it
        // by id (apply_spaces re-sorts; same-id upsert is idempotent).
        let space = Space {
            id: space_id.clone(),
            device_id: device_id.clone(),
            path: path.clone(),
            name: None,
            git_detected,
            git_checked_at: None,
            checkout_id: None,
            created_at: Utc::now(),
        };
        self.state.update(cx, |s, cx| {
            if !s.spaces.iter().any(|existing| existing.id == space.id) {
                s.spaces.push(space);
            }
            cx.notify();
        });
        let params = serde_json::json!({
            "op": "createSpace",
            "spaceId": space_id,
            "deviceId": device_id,
            "path": path,
            "gitDetected": git_detected,
        });
        let submit_id = space_id.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = engine.client().call(methods::MUTATE, params).await;
            this.update(cx, |shell, cx| {
                match result {
                    Ok(_) => {
                        shell.add_space = None;
                        shell.land_in_space(submit_id.clone(), cx);
                    }
                    Err(err) => {
                        // Roll the optimistic row back; surface the error inline.
                        shell.state.update(cx, |s, cx| {
                            s.spaces.retain(|space| space.id != submit_id);
                            cx.notify();
                        });
                        if let Some(flow) = shell.add_space.as_mut() {
                            flow.submit_busy = false;
                            flow.error = Some(format!("{err}").into());
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        });
        if let Some(flow) = self.add_space.as_mut() {
            flow.submit_task = Some(task);
        }
        cx.notify();
    }

    /// Go up to the parent folder (←, and ⌫ on an empty query).
    fn add_space_go_up(&mut self, cx: &mut Context<Self>) {
        let parent = self
            .add_space
            .as_ref()
            .and_then(|f| f.browser.ready())
            .and_then(|l| parent_path(&l.path));
        if let Some(parent) = parent {
            if let Some(flow) = self.add_space.as_mut() {
                flow.browser_repo = false; // unknown at the parent
            }
            self.load_space_folders(Some(parent), cx);
        }
    }

    /// Palette keys (bubbling from the focused search input) — every legend
    /// maps to a REAL key: ↑↓ (or ctrl-n/p) navigate, →/⏎ open the
    /// highlighted folder, ← up a level, ⇥ completes the query to the
    /// previewed folder name, ⌘⏎ add the OPEN folder, ⌫ (empty query) also
    /// goes up, esc closes. (Typing `/` also descends — see the Edited
    /// subscription.)
    fn add_space_key(&mut self, event: &gpui::KeyDownEvent, cx: &mut Context<Self>) {
        // ←/→ act on the FOLDERS, not the text cursor — the palette is a
        // navigator first; queries are short and edited with ⌫.
        match event.keystroke.key.as_str() {
            "right" => {
                self.add_space_open_active(cx);
                return;
            }
            "left" => {
                self.add_space_go_up(cx);
                return;
            }
            // Unbound in "PaletteSearch" (like enter), so it bubbles here
            // instead of editing text or moving focus.
            "tab" => {
                self.add_space_accept_completion(cx);
                return;
            }
            _ => {}
        }
        let key = popover::classify_key(
            event.keystroke.key.as_str(),
            event.keystroke.modifiers.platform,
            event.keystroke.modifiers.control,
        );
        match key {
            popover::MenuKey::Escape => {
                self.add_space = None;
                cx.notify();
            }
            popover::MenuKey::Up | popover::MenuKey::Down => {
                let count = self.add_space_filtered(cx).len();
                let delta = if key == popover::MenuKey::Up { -1 } else { 1 };
                if let Some(flow) = self.add_space.as_mut() {
                    flow.active = popover::menu_step(Some(flow.active), count, delta).unwrap_or(0);
                    // Keep the highlighted row in view as the cursor walks
                    // past the viewport (user-reported: the list didn't
                    // follow the keyboard).
                    flow.list_scroll.scroll_to_item(flow.active);
                    cx.notify();
                }
            }
            // ⏎ opens the highlighted folder (an alias for →); the space is
            // added with ⌘⏎ — and the chord acts on the folder OPEN in the
            // breadcrumbs, not the highlight. The highlight auto-rests on the
            // first row, so a chord that took it would add arbitrary
            // subfolders; the usual target (a repo root full of subfolders)
            // is only ever "the folder you're standing in".
            popover::MenuKey::Enter => self.add_space_open_active(cx),
            popover::MenuKey::ModEnter => self.submit_add_space(cx),
            popover::MenuKey::Backspace => {
                let empty = self
                    .add_space
                    .as_ref()
                    .is_some_and(|f| f.search.read(cx).is_empty());
                if empty {
                    self.add_space_go_up(cx);
                }
            }
            popover::MenuKey::Other => {}
        }
    }

    /// The palette card: ⌘K search bar (with the ⌘⏎ add / esc chips) ·
    /// breadcrumbs + folder list beside the Locations rail · kbd-hint footer.
    pub(super) fn render_add_space_overlay(
        &mut self,
        viewport: gpui::Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let theme = Theme::of(cx).clone();
        {
            let flow = self.add_space.as_mut()?;
            if std::mem::take(&mut flow.focus_pending) {
                let handle = flow.search.focus_handle(cx);
                window.focus(&handle, cx);
            }
        }
        let (
            search,
            error,
            submit_busy,
            active,
            loading,
            load_error,
            listing,
            focus,
            list_scroll,
            home,
            drives,
        ) = {
            let flow = self.add_space.as_ref()?;
            (
                flow.search.clone(),
                flow.error.clone(),
                flow.submit_busy,
                flow.active,
                matches!(flow.browser, Loadable::Loading | Loadable::Idle),
                flow.browser.error().map(str::to_string),
                flow.browser.ready().cloned(),
                flow.focus.clone(),
                flow.list_scroll.clone(),
                flow.home.clone(),
                flow.drives.ready().cloned().unwrap_or_default(),
            )
        };
        let rows = self.add_space_filtered(cx);
        // Push the completion preview into the input — the faint suffix ahead
        // of the caret that ⇥ accepts. Recomputed every render (query, active
        // row, and listing all move it); `set_ghost` no-ops when unchanged.
        let ghost = self
            .add_space_completion(cx)
            .map(|(_, suffix)| SharedString::from(suffix));
        search.update(cx, |input, cx| input.set_ghost(ghost, cx));
        let query_empty = search.read(cx).is_empty();
        let hairline = crate::theme::hairline(0.06);
        // The rail's active Locations row: the root that owns the browsed
        // path. Longest mount prefix wins; home outranks a drive covering it
        // (the System "/" row covers everything).
        let active_location: Option<LocationRow> = listing.as_ref().and_then(|l| {
            let mut best = home
                .as_deref()
                .filter(|h| path_under(&l.path, h))
                .map(|h| (h.trim_end_matches('/').len() + 1, LocationRow::Home));
            for (ix, drive) in drives.iter().enumerate() {
                if !path_under(&l.path, &drive.path) {
                    continue;
                }
                let len = drive.path.trim_end_matches('/').len();
                if best.is_none_or(|(b, _)| len > b) {
                    best = Some((len, LocationRow::Drive(ix)));
                }
            }
            best.map(|(_, row)| row)
        });
        // The drive whose mount folds into a breadcrumb (like the home dir
        // folds into the home crumb). System "/" keeps the plain full-path
        // crumbs.
        let active_drive: Option<&DriveEntry> = match active_location {
            Some(LocationRow::Drive(ix)) => drives
                .get(ix)
                .filter(|d| !d.path.trim_end_matches('/').is_empty()),
            _ => None,
        };

        // A quiet mono key-cap chip ("⌘K" / "esc") for the search bar ends.
        let key_chip = |theme: &Theme| {
            div()
                .h(px(22.0))
                .px(px(6.0))
                .rounded(px(5.0))
                .flex_none()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(2.0))
                .bg(crate::theme::ink(0.05))
                .text_size(crate::typography::ui_rems(11.0))
                .font_family(theme.font_mono.clone())
                .text_color(theme.text_muted.opacity(0.7))
        };

        // ── search bar (the ⌘K bar): summon chip · input · "⌘ Enter" add ·
        //    esc. The primary chip leads with the ⌘ glyph, then says "Enter"
        //    in words (user request — the bare return arrow read as noise).
        let submit_chip = popover::btn_primary(&theme, "")
            .id("add-space-submit")
            .h(px(22.0))
            .px(px(8.0))
            .py(px(0.0))
            // Match the key-cap chips beside it (rounded-5) — btn_primary's
            // rounded-8 at this size read as a different component.
            .rounded(px(5.0))
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .text_size(crate::typography::ui_rems(12.0))
            .when(submit_busy || listing.is_none(), |el| el.opacity(0.6))
            .on_click(cx.listener(|this, _, _, cx| this.submit_add_space(cx)))
            .when(!submit_busy, |el| {
                el.child(
                    icon(icons::COMMAND)
                        .size(px(11.0))
                        .text_color(theme.on_solid.opacity(0.8)),
                )
                .child(t!("sidebar_spaces.add_space.enter"))
            })
            .when(submit_busy, |el| {
                el.child(t!("sidebar_spaces.add_space.adding"))
            });
        // Header and footer sit a shade DEEPER than the body (the shared
        // recessed-band tone) — the bands frame the folder list, which stays
        // on the brighter tint.
        let card_radius = 14.0;
        let band = popover::band();
        let input_row = div()
            .h(px(46.0))
            .flex_none()
            .rounded_t(px(card_radius))
            .pl(px(12.0))
            .pr(px(10.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .bg(band)
            .border_b_1()
            .border_color(hairline)
            .child(
                key_chip(&theme)
                    .child(
                        icon(icons::COMMAND)
                            .size(px(11.0))
                            .text_color(theme.text_muted.opacity(0.7)),
                    )
                    .child(SharedString::from("K")),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(crate::typography::ui_rems(14.0))
                    .child(search.clone().into_any_element()),
            )
            .child(submit_chip)
            .child(
                key_chip(&theme)
                    .id("add-space-esc")
                    .cursor_pointer()
                    .hover(|s| s.bg(crate::theme::ink(0.09)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.add_space = None;
                        cx.notify();
                    }))
                    .child(SharedString::from("esc")),
            );

        // ── breadcrumbs ("~ / Projects / holt"): the quiet mono path voice,
        //    `/` separators. The home crumb stands in for the home dir —
        //    everything up to the resolved home path folds into it; below
        //    home the full path shows. Ancestors (home crumb included) are
        //    clickable.
        let crumbs: AnyElement = match &listing {
            Some(listing) => {
                let segments = breadcrumbs(&listing.path);
                let last = segments.len().saturating_sub(1);
                // Root "/" chip always folds; the home segments fold too when
                // the browsed path sits at/under home. A drive's mount folds
                // the same way — into a crumb named after the drive
                // ("~ / T7 Shield / projects").
                let at_home = home.as_deref() == Some(listing.path.as_str());
                let drive_crumb: Option<(SharedString, String, bool)> = active_drive.map(|d| {
                    let mount = d.path.trim_end_matches('/').to_string();
                    let at_mount = listing.path.trim_end_matches('/') == mount;
                    (SharedString::from(d.name.clone()), mount, at_mount)
                });
                let folded = 1 + match (&drive_crumb, home.as_deref()) {
                    (Some((_, mount, _)), _) => mount.split('/').filter(|s| !s.is_empty()).count(),
                    (None, Some(h))
                        if listing.path == h || listing.path.starts_with(&format!("{h}/")) =>
                    {
                        h.split('/').filter(|s| !s.is_empty()).count()
                    }
                    _ => 0,
                };
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .px(px(13.0))
                    .pt(px(10.0))
                    .pb(px(2.0))
                    .text_size(crate::typography::ui_rems(11.0))
                    .font_family(theme.font_mono.clone())
                    .child({
                        let crumb = div()
                            .id("add-space-crumb-home")
                            .px(px(3.0))
                            .rounded(px(4.0))
                            .child("~");
                        if at_home {
                            // Standing at home — the home crumb IS the
                            // current folder.
                            crumb
                                .text_color(theme.text.opacity(0.85))
                                .into_any_element()
                        } else {
                            crumb
                                .text_color(theme.text_muted.opacity(0.55))
                                .cursor_pointer()
                                .hover(|s| s.text_color(theme.text))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(flow) = this.add_space.as_mut() {
                                        flow.browser_repo = false;
                                    }
                                    this.load_space_folders(None, cx);
                                }))
                                .into_any_element()
                        }
                    })
                    .when_some(drive_crumb, |el, (name, mount, at_mount)| {
                        el.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .child(
                                    div()
                                        .text_color(theme.text_faint.opacity(0.7))
                                        .child(SharedString::from("/")),
                                )
                                .child({
                                    let crumb = div()
                                        .id("add-space-crumb-drive")
                                        .px(px(3.0))
                                        .rounded(px(4.0))
                                        .child(name);
                                    if at_mount {
                                        // Standing at the mount — the drive
                                        // crumb IS the current folder.
                                        crumb
                                            .text_color(theme.text.opacity(0.85))
                                            .into_any_element()
                                    } else {
                                        crumb
                                            .text_color(theme.text_muted.opacity(0.55))
                                            .cursor_pointer()
                                            .hover(|s| s.text_color(theme.text))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.add_space_goto_location(
                                                    Some(mount.clone()),
                                                    cx,
                                                );
                                            }))
                                            .into_any_element()
                                    }
                                }),
                        )
                    })
                    .children(segments.into_iter().enumerate().skip(folded).map(
                        |(ix, (label, full))| {
                            let is_last = ix == last;
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .child(
                                    div()
                                        .text_color(theme.text_faint.opacity(0.7))
                                        .child(SharedString::from("/")),
                                )
                                .child({
                                    let crumb = div()
                                        .id(("add-space-crumb", ix))
                                        .px(px(3.0))
                                        .rounded(px(4.0))
                                        .text_color(if is_last {
                                            theme.text.opacity(0.85)
                                        } else {
                                            theme.text_muted.opacity(0.55)
                                        })
                                        .child(SharedString::from(label));
                                    if is_last {
                                        crumb.into_any_element()
                                    } else {
                                        crumb
                                            .cursor_pointer()
                                            .hover(|s| s.text_color(theme.text))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(flow) = this.add_space.as_mut() {
                                                    flow.browser_repo = false;
                                                }
                                                this.load_space_folders(Some(full.clone()), cx);
                                            }))
                                            .into_any_element()
                                    }
                                })
                        },
                    ))
                    .into_any_element()
            }
            None => div().pt(px(6.0)).into_any_element(),
        };

        // ── folder list ─────────────────────────────────────────────────────
        let base_path = listing.as_ref().map(|l| l.path.clone()).unwrap_or_default();
        let list: AnyElement = if loading {
            div()
                .px(px(8.0))
                .py(px(6.0))
                .child(popover::skeleton_rows(
                    "add-space-skeleton",
                    &theme,
                    6,
                    cx.entity_id(),
                    cx,
                ))
                .into_any_element()
        } else if let Some(message) = load_error {
            // Classified at the write boundary (folder_browse_error): a
            // transport-shaped failure already reads as the engine being
            // unreachable; everything else is the engine's own folder error.
            popover::error_row(&theme, &message)
                .px(px(14.0))
                .py(px(10.0))
                .child(
                    popover::retry_button(&theme, t!("sidebar_spaces.add_space.retry"))
                        .id("add-space-retry")
                        .on_click(cx.listener(|this, _, _, cx| {
                            let path = this.add_space.as_ref().and_then(|f| f.browser_path.clone());
                            this.load_space_folders(path, cx);
                        })),
                )
                .into_any_element()
        } else if rows.is_empty() {
            div()
                .px(px(14.0))
                .py(px(16.0))
                .text_size(crate::typography::ui_rems(12.5))
                .text_color(theme.text_faint)
                .child(if query_empty {
                    t!("sidebar_spaces.add_space.empty_here")
                } else {
                    t!("sidebar_spaces.add_space.empty_match")
                })
                .into_any_element()
        } else {
            // The 6px gutters live on a WRAPPER, outside the scroll viewport:
            // in-content padding/spacers can't do it — the wheel's max offset
            // eats bottom padding, and `scroll_to_item` (keyboard) pins the
            // row's bottom to the viewport edge regardless.
            div()
                .flex_1()
                .min_h_0()
                .py(px(6.0))
                .child(
                    div()
                        .id("add-space-folders")
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(&list_scroll)
                        .px(px(8.0))
                        .flex()
                        .flex_col()
                        // The app-wide list rhythm (sidebar rows, menu rows): 2px.
                        .gap(px(2.0))
                        .children(rows.into_iter().enumerate().map(|(ix, entry)| {
                            let name: SharedString = entry.name.clone().into();
                            let full = crate::pickers::child_path(&base_path, &entry.name);
                            let is_repo = entry.is_repo;
                            popover::menu_row_nav(
                                &theme,
                                false,
                                ix == active,
                                format!("add-space-folder-{ix}"),
                            )
                            // The floating-card selection language: the wash
                            // plus the ring-only inset outline.
                            .when(ix == active, |el| {
                                el.shadow(crate::theme::card_selected_shadows())
                            })
                            .id(("add-space-folder", ix))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.add_space_descend(full.clone(), is_repo, cx);
                            }))
                            .child(
                                icon(icons::FOLDER)
                                    .size(px(15.0))
                                    .flex_none()
                                    .text_color(theme.text_muted.opacity(0.8)),
                            )
                            .child(div().flex_1().min_w_0().truncate().child(name))
                            // Repos get a quiet trailing branch glyph — the row
                            // you're usually hunting for announces itself.
                            .when(is_repo, |el| {
                                el.child(
                                    icon(icons::GIT_BRANCH)
                                        .size(px(13.0))
                                        .flex_none()
                                        .text_color(theme.text_muted.opacity(0.5)),
                                )
                            })
                        })),
                )
                .into_any_element()
        };

        // ── rail: Locations (home + this machine's mounted drives). Rows are
        //    the tab recipe (h-28 rounded-8 washes), vertical.
        let location_rows: Vec<(LocationRow, SharedString, &'static str, Option<String>)> =
            std::iter::once((
                LocationRow::Home,
                t!("sidebar_spaces.add_space.home").into(),
                icons::HOME,
                None,
            ))
            .chain(drives.iter().enumerate().map(|(ix, drive)| {
                (
                    LocationRow::Drive(ix),
                    SharedString::from(drive.name.clone()),
                    icons::HARD_DRIVE,
                    Some(drive.path.clone()),
                )
            }))
            .collect();
        let rail = div()
            .id("add-space-rail")
            .w(px(196.0))
            .flex_none()
            .border_l_1()
            .border_color(hairline)
            .px(px(8.0))
            .py(px(8.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            // Locations can outgrow the fixed body on mount-happy machines.
            .overflow_y_scroll()
            // Clicking a row rebrowses the palette at that root; the row
            // owning the browsed path carries the selection wash. Drives
            // arrive best-effort (ListDrives) — until then the section is
            // just Home, and on error it stays that way.
            .child(
                div()
                    .px(px(8.0))
                    .pt(px(2.0))
                    .pb(px(4.0))
                    .text_size(crate::typography::ui_rems(11.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text_muted.opacity(0.6))
                    .child(t!("sidebar_spaces.add_space.locations")),
            )
            .children(location_rows.into_iter().enumerate().map(
                |(ix, (row, name, glyph, path))| {
                    let is_active = active_location == Some(row);
                    div()
                        .id(("add-space-location", ix))
                        .h(px(28.0))
                        .px(px(8.0))
                        .rounded(px(8.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .text_size(crate::typography::ui_rems(12.5))
                        .cursor_pointer()
                        .when(is_active, |el| {
                            // The floating-card selection language:
                            // wash + ring-only inset outline.
                            el.bg(crate::theme::card_selected_bg())
                                .shadow(crate::theme::card_selected_shadows())
                                .text_color(theme.text)
                        })
                        .when(!is_active, |el| {
                            el.text_color(theme.text_muted.opacity(0.7))
                                .hover(|s| s.bg(theme.element_hover))
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.add_space_goto_location(path.clone(), cx);
                        }))
                        .child(
                            icon(glyph)
                                .size(px(14.0))
                                .flex_none()
                                .text_color(theme.text_muted.opacity(0.8)),
                        )
                        .child(div().flex_1().min_w_0().truncate().child(name))
                },
            ));

        // ── body: folder column (crumbs + list) beside the Locations rail.
        //    FIXED height — sparse folders and loading skeletons must not
        //    resize the card (the list fills and scrolls).
        let body = div()
            .h(px(330.0))
            .flex()
            .flex_row()
            .items_stretch()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(crumbs)
                    .child(list),
            )
            .child(rail);

        // ── footer: the shared key-cap legend voice (popover::key_hint).
        let footer = div()
            .flex_none()
            .rounded_b(px(card_radius))
            .bg(band)
            .border_t_1()
            .border_color(hairline)
            .px(px(12.0))
            .py(px(8.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .child(palette_key_hint_pair(
                &theme,
                icons::ARROW_UP,
                icons::ARROW_DOWN,
                t!("sidebar_spaces.add_space.hint_navigate"),
            ))
            .child(palette_key_hint(
                &theme,
                icons::ARROW_LEFT,
                t!("sidebar_spaces.add_space.hint_up"),
            ))
            .child(palette_key_hint(
                &theme,
                icons::ARROW_RIGHT,
                t!("sidebar_spaces.add_space.hint_open"),
            ))
            .child(palette_key_hint_text(
                &theme,
                "tab",
                t!("sidebar_spaces.add_space.hint_complete"),
            ))
            .when_some(error, |el, message| {
                el.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(crate::typography::ui_rems(11.0))
                        .text_color(theme.danger)
                        .child(message),
                )
            });

        let card =
            popover::palette_card(&theme, px(680.0), card_radius)
                .id("add-space-palette")
                // On the keyboard dispatch path (see `AddSpaceFlow::focus`) — the
                // pickers' proven structure for frame-level keys with a focused
                // child input.
                .track_focus(&focus)
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                    this.add_space_key(event, cx)
                }))
                // Clicking the scrim dismisses (user requirement) — same close
                // path as Escape.
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.add_space = None;
                    cx.notify();
                }))
                .child(input_row)
                .child(body)
                .child(footer)
                .into_any_element();
        // The glass-modal variant: lighter scrim, so the palette reads like
        // the popovers instead of a flat slab over a 60% dim (user request).
        Some(popover::modal_glass("add-space-dialog", viewport, card))
    }

    // ---- space context menu / rename / delete overlays ----

    fn close_space_menu(&mut self, cx: &mut Context<Self>) {
        if self.space_menu.begin_close() {
            popover::reap_popup(cx, |shell: &mut Self| &mut shell.space_menu);
            cx.notify();
        }
    }

    pub(super) fn open_rename_space(&mut self, space_id: String, cx: &mut Context<Self>) {
        self.close_space_menu(cx);
        let current = self
            .state
            .read(cx)
            .space_row(&space_id)
            .map(|s| s.display_name().to_string())
            .unwrap_or_default();
        let input =
            cx.new(|cx| ComposerInput::new(t!("sidebar_spaces.space_menu.name_placeholder"), cx));
        input.update(cx, |input, cx| input.set_text(current, cx));
        let events = cx.subscribe(&input, |this: &mut Shell, _, event, cx| {
            if matches!(event, ComposerInputEvent::Submitted) {
                this.submit_rename_space(cx);
            }
        });
        self.rename_space_dialog = Some(RenameSpaceDialog {
            space_id,
            input,
            focus_pending: true,
            _events: events,
        });
        cx.notify();
    }

    pub(super) fn submit_rename_space(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = self.rename_space_dialog.take() else {
            return;
        };
        let name = dialog.input.read(cx).text().trim().to_string();
        if !name.is_empty() {
            self.mutate(
                serde_json::json!({ "op": "renameSpace", "spaceId": dialog.space_id, "name": name }),
                cx,
            );
        }
        cx.notify();
    }

    pub(super) fn delete_space(&mut self, space_id: String, cx: &mut Context<Self>) {
        self.delete_space_confirm = None;
        // Modified file tabs stop the removal for a combined Save/Discard/
        // Cancel decision — the space's records cannot take unsaved work
        // with them (decision 11; multi-file closure).
        if self.space_removal_needs_draft_decision(&space_id, cx) {
            self.dirty_space_close = Some(space_id);
            cx.notify();
            return;
        }
        self.mutate(
            serde_json::json!({ "op": "deleteSpace", "spaceId": space_id }),
            cx,
        );
        // The space's file editing state AND its persisted navigation
        // record go with it — after the draft decision above, so no buffer
        // is dropped while it still matters. Cancelling the removal never
        // reaches here; the record stands.
        self.file_state.purge_space(&space_id);
        self.settings.file_navigation.remove(&space_id);
        self.schedule_save(cx);
        cx.notify();
    }

    /// Space context menu + rename dialog + delete confirm (appended to the
    /// shell's overlay list).
    pub(super) fn render_space_overlays(
        &mut self,
        viewport: gpui::Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = Theme::of(cx).clone();
        let mut overlays: Vec<AnyElement> = Vec::new();

        if let Some((space_id, position)) = self.space_menu.get().cloned()
            && space_id != holt_proto::HOME_SPACE_ID
        {
            let closing = self.space_menu.closing_since();
            let rename_id = space_id.clone();
            let delete_id = space_id.clone();
            let menu = popover::popover_card(&theme)
                .w(px(170.0))
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.close_space_menu(cx);
                }))
                .flex()
                .flex_col()
                .child(
                    popover::menu_row(&theme, false, format!("space-menu-rename-{space_id}"))
                        .id("space-menu-rename")
                        .debug_selector(|| "space-menu-rename".into())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_rename_space(rename_id.clone(), cx)
                        }))
                        .child(icon(icons::PEN).size(px(16.0)).text_color(theme.text_muted))
                        .child(t!("sidebar_spaces.space_menu.rename_ellipsis")),
                )
                .child(popover::menu_separator())
                .child(
                    popover::menu_row(&theme, false, format!("space-menu-delete-{space_id}"))
                        .id("space-menu-delete")
                        .debug_selector(|| "space-menu-delete".into())
                        .text_color(theme.danger)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.close_space_menu(cx);
                            this.delete_space_confirm = Some(delete_id.clone());
                            cx.notify();
                        }))
                        .child(
                            icon(icons::TRASH_BIN_MINIMALISTIC)
                                .size(px(16.0))
                                .text_color(theme.danger),
                        )
                        .child(t!("sidebar_spaces.space_menu.remove_ellipsis")),
                )
                .into_any_element();
            overlays.push(popover::menu_at(
                "space-context-menu",
                position,
                menu,
                closing,
            ));
        }

        if let Some(dialog) = &mut self.rename_space_dialog {
            if std::mem::take(&mut dialog.focus_pending) {
                window.focus(&dialog.input.focus_handle(cx), cx);
            }
            let input = dialog.input.clone();
            let card = popover::dialog_card(&theme)
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.rename_space_dialog = None;
                    cx.notify();
                }))
                .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, _, cx| {
                    if ev.keystroke.key == "escape" {
                        this.rename_space_dialog = None;
                        cx.notify();
                    }
                }))
                .child(popover::dialog_title(
                    &theme,
                    &t!("sidebar_spaces.space_menu.rename_title"),
                ))
                .child(
                    div()
                        .mt(px(12.0))
                        .child(popover::dialog_field(input.into_any_element())),
                )
                .child(
                    div()
                        .mt(px(16.0))
                        .flex()
                        .flex_row()
                        .justify_end()
                        .gap(px(8.0))
                        .child(
                            popover::btn_ghost(
                                &theme,
                                &t!("sidebar_spaces.space_menu.cancel"),
                                "rename-space-cancel",
                            )
                            .id("rename-space-cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.rename_space_dialog = None;
                                cx.notify();
                            })),
                        )
                        .child(
                            popover::btn_primary(&theme, &t!("sidebar_spaces.space_menu.rename"))
                                .id("rename-space-save")
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.submit_rename_space(cx)),
                                ),
                        ),
                )
                .into_any_element();
            overlays.push(popover::modal("rename-space-dialog", viewport, card));
        }

        if let Some(space_id) = self.delete_space_confirm.clone() {
            let (name, count) = {
                let state = self.state.read(cx);
                let space = state.space_row(&space_id);
                (
                    space
                        .map(|s| s.display_name().to_string())
                        .unwrap_or_else(|| {
                            t!("sidebar_spaces.space_menu.delete_this_project").into()
                        }),
                    state.chats_in_space(&space_id).len(),
                )
            };
            let copy = if count == 1 {
                t!("sidebar_spaces.space_menu.delete_confirm_one", name = name)
            } else {
                t!(
                    "sidebar_spaces.space_menu.delete_confirm_other",
                    name = name,
                    count = count
                )
            };
            let card = popover::dialog_card(&theme)
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.delete_space_confirm = None;
                    cx.notify();
                }))
                .child(popover::dialog_title(
                    &theme,
                    &t!("sidebar_spaces.space_menu.remove_title"),
                ))
                .child(div().mt(px(6.0)).child(popover::dialog_body(&theme, copy)))
                .child(
                    div()
                        .mt(px(16.0))
                        .flex()
                        .flex_row()
                        .justify_end()
                        .gap(px(8.0))
                        .child(
                            popover::btn_ghost(
                                &theme,
                                &t!("sidebar_spaces.space_menu.cancel"),
                                "delete-space-cancel",
                            )
                            .id("delete-space-cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.delete_space_confirm = None;
                                cx.notify();
                            })),
                        )
                        .child(
                            popover::btn_danger(&theme, &t!("sidebar_spaces.space_menu.remove"))
                                .id("delete-space-confirm")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.delete_space(space_id.clone(), cx)
                                })),
                        ),
                )
                .into_any_element();
            overlays.push(popover::modal("delete-space-dialog", viewport, card));
        }

        overlays
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone as _, Utc};

    use super::*;
    use crate::settings::{SidebarOrganization, SidebarSort};

    fn chat(id: &str) -> holt_proto::Chat {
        holt_proto::Chat {
            id: id.into(),
            device_id: "device".into(),
            title: None,
            title_source: Default::default(),
            title_task_started: false,
            archived: false,
            pinned: false,
            cwd: None,
            branch: None,
            checkout_id: None,
            source_context: None,
            config: None,
            last_message_preview: None,
            last_message_at: Some(Utc.timestamp_opt(10, 0).unwrap()),
            created_at: Utc.timestamp_opt(5, 0).unwrap(),
            space_id: None,
            last_seen_at: None,
            room_gen: None,
            compact_before_next_turn: false,
            plan_mode: None,
            worktree: None,
            provider_mode: false,
            routine_run: None,
            goal: None,
        }
    }

    #[test]
    fn equal_sidebar_timestamps_sort_by_stable_chat_id() {
        let alpha = chat("alpha");
        let beta = chat("beta");
        let manual = std::collections::HashMap::new();
        assert!(compare_sidebar_chats(SidebarSort::Created, &manual, &alpha, &beta).is_lt());
        assert!(compare_sidebar_chats(SidebarSort::LastUpdated, &manual, &alpha, &beta).is_lt());
        assert!(compare_sidebar_chats(SidebarSort::Manual, &manual, &alpha, &beta).is_lt());
    }

    #[test]
    fn manual_sort_follows_the_stored_order_with_new_chats_first() {
        let order = vec!["b".to_string(), "a".to_string()];
        let manual = manual_ranks(&order);
        let mut chats = [chat("a"), chat_at("fresh", 1, 50), chat("b")];
        chats.sort_by(|l, r| compare_sidebar_chats(SidebarSort::Manual, &manual, l, r));
        let ids: Vec<&str> = chats.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["fresh", "b", "a"]);
    }

    /// A message send bumps `last_message_at`, which drives the row sort —
    /// the project sections themselves must stay at the space display order
    /// (the picker's and filter menu's), with a section whose space the map
    /// does not know trailing in first-row order.
    #[test]
    fn project_sections_follow_space_display_order_not_row_recency() {
        // Recency puts the zeta chat first; display order ranks alpha first.
        let rows = vec![
            (ChatIndicator::Idle, {
                let mut c = chat_at("zeta-chat", 100, 100);
                c.space_id = Some("space-zeta".into());
                c
            }),
            (ChatIndicator::Idle, {
                let mut c = chat_at("alpha-chat", 50, 50);
                c.space_id = Some("space-alpha".into());
                c
            }),
            // No space: the dangling "unknown" pseudo-group.
            (ChatIndicator::Idle, chat_at("homeless", 10, 10)),
        ];
        let ranks =
            std::collections::HashMap::from([("space-alpha", 0usize), ("space-zeta", 1usize)]);
        let groups = group_sidebar_chats(rows, SidebarOrganization::ByProject, Utc::now(), &ranks);
        let keys: Vec<String> = groups
            .iter()
            .map(|(group, _)| group.as_ref().unwrap().collapse_key())
            .collect();
        assert_eq!(
            keys,
            ["list:space-alpha", "list:space-zeta", "list:unknown"]
        );
        // Rows inside a section keep the incoming recency order.
        let alpha_rows = &groups[0].1;
        assert_eq!(alpha_rows[0].1.id.as_str(), "alpha-chat");
    }

    #[test]
    fn timeline_buckets_follow_local_calendar_weeks() {
        let today = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap(); // Thursday
        let day = |days: i64| today - chrono::Duration::days(days);
        assert_eq!(TimelineBucket::of(day(-1), today), TimelineBucket::Today);
        assert_eq!(TimelineBucket::of(today, today), TimelineBucket::Today);
        assert_eq!(TimelineBucket::of(day(1), today), TimelineBucket::Yesterday);
        assert_eq!(TimelineBucket::of(day(3), today), TimelineBucket::ThisWeek);
        assert_eq!(TimelineBucket::of(day(4), today), TimelineBucket::Earlier);

        // On Monday there is no earlier day in the current week: Saturday
        // belongs to Earlier, not This week.
        let monday = NaiveDate::from_ymd_opt(2026, 10, 5).unwrap();
        assert_eq!(
            TimelineBucket::of(monday - chrono::Duration::days(2), monday),
            TimelineBucket::Earlier
        );
    }

    #[test]
    fn timeline_timestamps_match_their_bucket() {
        let today = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
        let at = |year, month, day, hour, minute| {
            Utc.with_ymd_and_hms(year, month, day, hour, minute, 0)
                .unwrap()
        };
        assert_eq!(
            format_timeline_timestamp(at(2026, 10, 1, 9, 24), today),
            "09:24"
        );
        assert_eq!(
            format_timeline_timestamp(at(2026, 9, 30, 21, 30), today),
            "21:30"
        );
        assert_eq!(
            format_timeline_timestamp(at(2026, 9, 28, 14, 20), today),
            "Mon 14:20"
        );
        assert_eq!(
            format_timeline_timestamp(at(2026, 6, 12, 8, 0), today),
            "Jun 12"
        );
        assert_eq!(
            format_timeline_timestamp(at(2025, 12, 31, 8, 0), today),
            "Dec 31, 2025"
        );
    }

    #[test]
    fn timeline_groups_stay_chronological_under_creation_sort() {
        let now = Utc::now();
        let recent = chat_at("recent", now.timestamp(), now.timestamp());
        let yesterday = now - chrono::Duration::days(1);
        let older = chat_at("older", yesterday.timestamp(), now.timestamp());
        let earlier = now - chrono::Duration::days(40);
        let earliest = chat_at("earliest", earlier.timestamp(), earlier.timestamp());
        // Creation order is the reverse of the timeline order. The grouping
        // function preserves that row order within a bucket, not across buckets.
        let rows = vec![
            (ChatIndicator::Idle, earliest),
            (ChatIndicator::Idle, older),
            (ChatIndicator::Idle, recent),
        ];
        let groups = group_sidebar_chats(
            rows,
            SidebarOrganization::ByTimeline,
            now,
            &std::collections::HashMap::new(),
        );
        let keys: Vec<String> = groups
            .iter()
            .map(|(group, _)| group.as_ref().unwrap().collapse_key())
            .collect();
        assert_eq!(
            keys,
            [
                "list:timeline:today",
                "list:timeline:yesterday",
                "list:timeline:earlier"
            ]
        );
        let ids: Vec<&str> = groups
            .iter()
            .flat_map(|(_, rows)| rows)
            .map(|(_, chat)| chat.id.as_str())
            .collect();
        assert_eq!(ids, ["recent", "older", "earliest"]);
    }

    #[test]
    fn attention_timestamps_only_suffix_finished_and_idle_rows() {
        let _guard = crate::i18n::tests::locale_lock();
        let now = Utc.with_ymd_and_hms(2026, 10, 1, 12, 0, 0).unwrap();
        let earlier = now - chrono::Duration::minutes(12);
        assert_eq!(
            format_attention_timestamp(earlier, now, ChatIndicator::Working),
            "12m"
        );
        assert_eq!(
            format_attention_timestamp(earlier, now, ChatIndicator::Completed),
            "12m ago"
        );
        assert_eq!(
            format_attention_timestamp(earlier, now, ChatIndicator::Idle),
            "12m ago"
        );
        assert_eq!(
            format_attention_timestamp(now, now, ChatIndicator::Idle),
            "now"
        );
    }

    #[test]
    fn attention_groups_keep_every_status_in_a_fixed_order() {
        let rows = vec![
            (ChatIndicator::Working, chat("working")),
            (ChatIndicator::Completed, chat("completed")),
            (ChatIndicator::Idle, chat("idle")),
            (ChatIndicator::AwaitingInput, chat("awaiting")),
            (ChatIndicator::Errored, chat("errored")),
        ];
        let groups = group_sidebar_chats(
            rows,
            SidebarOrganization::ByAttention,
            Utc::now(),
            &std::collections::HashMap::new(),
        );
        let keys: Vec<String> = groups
            .iter()
            .map(|(group, _)| group.as_ref().unwrap().collapse_key())
            .collect();
        assert_eq!(
            keys,
            [
                "list:attention:needs-attention",
                "list:attention:recently-finished",
                "list:attention:idle"
            ]
        );
        let ids: Vec<&str> = groups
            .iter()
            .flat_map(|(_, rows)| rows)
            .map(|(_, chat)| chat.id.as_str())
            .collect();
        assert_eq!(ids, ["working", "awaiting", "errored", "completed", "idle"]);
    }

    #[test]
    fn projects_fold_only_after_ten_sessions() {
        let project = SidebarGroup::Project("space-1".into());
        let collapsed = std::collections::HashSet::new();
        let mut expanded = std::collections::HashSet::new();
        expanded.insert("space-1".to_string());

        assert_eq!(
            sidebar_group_resting_row_count(Some(&project), 10, &collapsed),
            10
        );
        assert_eq!(
            sidebar_group_resting_row_count(Some(&project), 11, &collapsed),
            SIDEBAR_PROJECT_PREVIEW_ROWS
        );
        assert_eq!(
            sidebar_group_resting_row_count(Some(&project), 11, &expanded),
            11
        );
        assert!(!sidebar_group_has_session_toggle(Some(&project), 10));
        assert!(sidebar_group_has_session_toggle(Some(&project), 11));
    }

    #[test]
    fn sidebar_disclosure_motion_lands_exactly_on_its_target() {
        let mut tween = SidebarDisclosureMotion::new(1, 240.0, 0.0);
        tween.started = std::time::Instant::now() - motion::COLLAPSE.total().mul_f32(2.0);
        assert_eq!(tween.current(), 0.0);
        assert!(!tween.animating());
    }

    // ---- sidebar view options ----

    /// [`chat`] with the two timestamps the sort orders read.
    fn home_space() -> holt_proto::Space {
        holt_proto::Space {
            id: holt_proto::HOME_SPACE_ID.into(),
            device_id: "test-device".into(),
            path: "/tmp/holt-home".into(),
            name: Some("Home".into()),
            git_detected: false,
            git_checked_at: None,
            checkout_id: None,
            created_at: Utc::now(),
        }
    }

    fn chat_at(id: &str, updated: i64, created: i64) -> holt_proto::Chat {
        holt_proto::Chat {
            last_message_at: Some(Utc.timestamp_opt(updated, 0).unwrap()),
            created_at: Utc.timestamp_opt(created, 0).unwrap(),
            ..chat(id)
        }
    }

    /// Renders just the view-options card (its real render path) so the test
    /// can drive its rows without standing up the whole sidebar.
    struct ViewMenuHarness {
        shell: Entity<Shell>,
        _observe: Subscription,
    }

    impl Render for ViewMenuHarness {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = Theme::of(cx).clone();
            let menu = self
                .shell
                .update(cx, |shell, cx| shell.render_sidebar_view_menu(&theme, cx));
            div().size_full().child(menu)
        }
    }

    /// Boots a shell over two project-less sessions whose recency order and
    /// creation order disagree — the two sort rows must read differently.
    fn view_menu_shell(
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<AppState>, Entity<Shell>, tempfile::TempDir) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        cx.update(|cx| crate::settings::init(UiSettings::default(), data_dir.clone(), cx));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.workspace_scope = Some(holt_proto::WorkspaceScope::Local);
            state.local_device_id = Some("test-device".into());
            state.spaces.push(home_space());
            // "recent" was touched last; "older" was created last. Both
            // live in the Home space (ADR-home-space-for-project-less-chats: no spaceless rows).
            let mut recent = chat_at("recent", 10, 1);
            recent.space_id = Some(holt_proto::HOME_SPACE_ID.into());
            let mut older = chat_at("older", 5, 9);
            older.space_id = Some(holt_proto::HOME_SPACE_ID.into());
            state.chats.push(recent);
            state.chats.push(older);
            state
        });
        let shell = cx.new(|cx| {
            Shell::new(
                state.clone(),
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            )
        });
        (state, shell, dir)
    }

    /// A sort pick is a single choice: it reorders the sidebar list, persists,
    /// and closes the card.
    #[gpui::test]
    fn view_menu_sort_reorders_the_list_and_closes(cx: &mut gpui::TestAppContext) {
        let (_, shell, _dir) = view_menu_shell(cx);
        let (_, cx) = cx.add_window_view(|window, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            shell.update(cx, |shell, cx| shell.open_sidebar_view_menu(window, cx));
            ViewMenuHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.run_until_parked();
        shell.update(cx, |shell, cx| {
            assert_eq!(
                shell.sidebar_visible_order(cx),
                vec!["recent".to_string(), "older".to_string()]
            )
        });

        let created = cx
            .debug_bounds("sidebar-view-row-4")
            .expect("the card is up")
            .center();
        cx.simulate_click(created, Default::default());
        cx.run_until_parked();

        shell.update(cx, |shell, cx| {
            assert_eq!(shell.settings.sidebar_sort, SidebarSort::Created);
            assert_eq!(
                shell.sidebar_visible_order(cx),
                vec!["older".to_string(), "recent".to_string()]
            );
            assert!(shell.sidebar_view_menu.closing_since().is_some());
        });
        cx.update(|_, cx| {
            assert_eq!(
                crate::settings::current(cx).sidebar_sort,
                SidebarSort::Created
            )
        });
    }

    #[gpui::test]
    fn view_menu_switches_to_timeline_and_persists(cx: &mut gpui::TestAppContext) {
        let (_, shell, _dir) = view_menu_shell(cx);
        let (_, cx) = cx.add_window_view(|window, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            shell.update(cx, |shell, cx| shell.open_sidebar_view_menu(window, cx));
            ViewMenuHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.run_until_parked();

        let timeline = cx
            .debug_bounds("sidebar-view-row-1")
            .expect("the timeline row is rendered")
            .center();
        cx.simulate_click(timeline, Default::default());
        cx.run_until_parked();

        shell.read_with(cx, |shell, _| {
            assert_eq!(
                shell.settings.sidebar_organization,
                SidebarOrganization::ByTimeline
            );
            assert!(shell.sidebar_view_menu.closing_since().is_some());
        });
        cx.update(|_, cx| {
            assert_eq!(
                crate::settings::current(cx).sidebar_organization,
                SidebarOrganization::ByTimeline
            );
        });
    }

    #[gpui::test]
    fn view_menu_switches_to_attention_and_persists(cx: &mut gpui::TestAppContext) {
        let (_, shell, _dir) = view_menu_shell(cx);
        let (_, cx) = cx.add_window_view(|window, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            shell.update(cx, |shell, cx| shell.open_sidebar_view_menu(window, cx));
            ViewMenuHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.run_until_parked();

        let attention = cx
            .debug_bounds("sidebar-view-row-2")
            .expect("the attention row is rendered")
            .center();
        cx.simulate_click(attention, Default::default());
        cx.run_until_parked();

        shell.read_with(cx, |shell, _| {
            assert_eq!(
                shell.settings.sidebar_organization,
                SidebarOrganization::ByAttention
            );
            assert!(shell.sidebar_view_menu.closing_since().is_some());
        });
        cx.update(|_, cx| {
            assert_eq!(
                crate::settings::current(cx).sidebar_organization,
                SidebarOrganization::ByAttention
            );
        });
    }

    #[gpui::test]
    fn view_menu_has_only_grouping_and_sort_rows(cx: &mut gpui::TestAppContext) {
        let (_, shell, _dir) = view_menu_shell(cx);
        let (_, cx) = cx.add_window_view(|window, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            shell.update(cx, |shell, cx| shell.open_sidebar_view_menu(window, cx));
            ViewMenuHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.run_until_parked();

        assert!(cx.debug_bounds("sidebar-view-row-0").is_some());
        assert!(cx.debug_bounds("sidebar-view-row-5").is_some());
        assert!(cx.debug_bounds("sidebar-view-row-6").is_none());

        cx.simulate_keystrokes("escape");
        shell.read_with(cx, |shell, _| {
            assert!(shell.sidebar_view_menu.closing_since().is_some())
        });
    }

    // ---- spaces menu row "..." affordance ----

    /// Renders the open spaces dropdown plus the shell's overlay layer (where
    /// the context menu paints) so the test can drive both.
    struct SpacesMenuHarness {
        shell: Entity<Shell>,
        _observe: Subscription,
    }

    impl Render for SpacesMenuHarness {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = Theme::of(cx).clone();
            let menu = self
                .shell
                .update(cx, |shell, cx| shell.render_spaces_menu(&theme, cx));
            let overlays = self.shell.update(cx, |shell, cx| {
                shell.render_space_overlays(window.viewport_size(), window, cx)
            });
            div().size_full().child(menu).children(overlays)
        }
    }

    /// Boots a shell over one project — the dropdown lists it between "All
    /// projects" (0) and "New project…" (2).
    fn spaces_menu_shell(
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<AppState>, Entity<Shell>, tempfile::TempDir) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        cx.update(|cx| crate::settings::init(UiSettings::default(), data_dir.clone(), cx));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.workspace_scope = Some(holt_proto::WorkspaceScope::Local);
            state.local_device_id = Some("test-device".into());
            state.spaces.push(
                serde_json::from_value(serde_json::json!({
                    "id": "space-1", "deviceId": "test-device",
                    "path": "/tmp/space-1", "createdAt": "2026-09-07T00:00:00Z"
                }))
                .unwrap(),
            );
            state
        });
        let shell = cx.new(|cx| {
            Shell::new(
                state.clone(),
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            )
        });
        (state, shell, dir)
    }

    /// macOS with its traffic lights: the cluster runs 88..202 and parks
    /// whatever follows it at 210. The trigger — 29px and the sidebar's 8px
    /// gutter — needs the edge at 247: past the 208 minimum, under the 256
    /// default (issue #127).
    #[test]
    fn view_options_trigger_fits_the_titlebar_row_only_past_the_cluster() {
        // 88 + the cluster's 114 + one group gap.
        let park = 210.0;
        assert!(!sidebar_view_trigger_clears_cluster(SIDEBAR_MIN, park));
        assert!(!sidebar_view_trigger_clears_cluster(246.9, park));
        assert!(sidebar_view_trigger_clears_cluster(247.0, park));
        assert!(sidebar_view_trigger_clears_cluster(SIDEBAR_DEFAULT, park));
        // Linux without left captions runs the cluster from 10: the minimum
        // width already clears it.
        assert!(sidebar_view_trigger_clears_cluster(SIDEBAR_MIN, 132.0));
    }

    /// The whole shell with its sidebar out at `sidebar_width`. Reduced motion
    /// lands width changes at once, so bounds read the resting layout.
    fn view_trigger_shell(
        cx: &mut gpui::TestAppContext,
        sidebar_width: f32,
    ) -> (Entity<Shell>, &mut gpui::VisualTestContext) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| crate::settings::init(UiSettings::default(), dir.path(), cx));
        cx.update(|cx| crate::motion::set_reduced_motion(cx, true));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.workspace_scope = Some(holt_proto::WorkspaceScope::Local);
            state.local_device_id = Some("test-device".into());
            state.spaces.push(home_space());
            state
        });
        let (shell, visual) = cx.add_window_view(|_, cx| {
            let mut shell = Shell::new(
                state,
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            );
            shell.debug_gate = Some(crate::state::GatePhase::Ready);
            shell.settings.sidebar_collapsed = false;
            shell.settings.sidebar_width = sidebar_width;
            shell
        });
        visual.simulate_resize(gpui::size(px(1_280.0), px(800.0)));
        visual.run_until_parked();
        (shell, visual)
    }

    /// The view-options trigger's left edge past the new-session `+`'s right
    /// one while the two share a row; `None` when they sit on different rows.
    fn gap_on_a_shared_row(visual: &mut gpui::VisualTestContext) -> Option<gpui::Pixels> {
        let plus = visual
            .debug_bounds("titlebar-new-session")
            .expect("the cluster's new-session +");
        let trigger = visual
            .debug_bounds("sidebar-view-options")
            .expect("the view-options trigger");
        (trigger.top() < plus.bottom() && plus.top() < trigger.bottom())
            .then(|| trigger.left() - plus.right())
    }

    fn opens_the_card(shell: &Entity<Shell>, visual: &mut gpui::VisualTestContext, note: &str) {
        let trigger = visual
            .debug_bounds("sidebar-view-options")
            .expect("the view-options trigger shows")
            .center();
        visual.simulate_click(trigger, Default::default());
        visual.run_until_parked();
        shell.read_with(visual, |shell, _| {
            assert!(shell.sidebar_view_menu.is_open(), "{note}")
        });
    }

    /// Issue #127: the trigger follows the dragged sidebar edge while the
    /// window-control cluster stays pinned at the window's top-left, so at
    /// the minimum width it landed on the new-session `+`. There the two stay
    /// apart — on macOS the row has no room (the cluster ends at 202), so the
    /// trigger drops beside the project filter — a press still opens the
    /// card, and a collapsed sidebar mounts no trigger at all: clipped to
    /// nothing, it would still be the sidebar's keyboard tab stop.
    #[gpui::test]
    fn view_options_trigger_at_the_minimum_width_stays_clear_of_the_cluster(
        cx: &mut gpui::TestAppContext,
    ) {
        let (shell, visual) = view_trigger_shell(cx, SIDEBAR_MIN);

        let gap = gap_on_a_shared_row(visual);
        assert!(
            gap.is_none_or(|gap| gap >= px(TITLEBAR_GROUP_GAP)),
            "a group gap off the + when they share a row: {gap:?}"
        );
        if cfg!(target_os = "macos") {
            assert_eq!(gap, None, "the trigger leaves the titlebar row");
        }
        opens_the_card(&shell, visual, "the card opens at the minimum width");

        shell.update(visual, |shell, cx| shell.toggle_sidebar(cx));
        visual.run_until_parked();
        assert!(
            visual.debug_bounds("sidebar-view-options").is_none(),
            "a collapsed sidebar mounts no view-options trigger"
        );
    }

    /// At the default width the titlebar row has room: the trigger rides it
    /// a group gap past the `+` on macOS/Linux, and opens its card there.
    #[gpui::test]
    fn view_options_trigger_at_the_default_width_rides_the_titlebar_row(
        cx: &mut gpui::TestAppContext,
    ) {
        let (shell, visual) = view_trigger_shell(cx, SIDEBAR_DEFAULT);

        let gap = gap_on_a_shared_row(visual);
        assert!(
            gap.is_none_or(|gap| gap >= px(TITLEBAR_GROUP_GAP)),
            "a group gap off the + when they share a row: {gap:?}"
        );
        if !cfg!(target_os = "windows") {
            assert!(gap.is_some(), "the trigger rides the titlebar row");
        }
        opens_the_card(&shell, visual, "the card opens at the default width");
    }

    #[gpui::test]
    fn pane_toggles_reanchor_from_midflight_width(cx: &mut gpui::TestAppContext) {
        let (shell, visual) = view_trigger_shell(cx, SIDEBAR_DEFAULT);
        visual.update(|_, cx| crate::motion::set_reduced_motion(cx, false));
        let elapsed = std::time::Duration::from_millis(60);

        // Sidebar: open → start collapsing → toggle halfway back open.
        shell.update(visual, |shell, cx| {
            shell.reduced_motion = false;
            shell.settings.sidebar_collapsed = true;
            shell.sidebar_tween = Some(WidthTween::new(SIDEBAR_DEFAULT, 0.0).backdated(elapsed));
            shell.toggle_sidebar(cx);
            let from = shell
                .sidebar_tween
                .expect("reversal creates a tween")
                .start_value();
            assert!(
                from > 0.0 && from < SIDEBAR_DEFAULT,
                "sidebar reversal starts mid-flight, got {from}"
            );
            assert!(!shell.settings.sidebar_collapsed);
        });

        // Terminal: start opening → toggle halfway back closed.
        shell.update_in(visual, |shell, window, cx| {
            shell.reduced_motion = false;
            let key = shell.panel_key(cx);
            let target = shell.settings.terminal_height;
            shell.panels.toggle_terminal(&key);
            shell.terminal_tween = Some(WidthTween::new(0.0, target).backdated(elapsed));
            shell.toggle_terminal(window, cx);
            let from = shell
                .terminal_tween
                .expect("reversal creates a tween")
                .start_value();
            assert!(
                from > 0.0 && from < target,
                "terminal reversal starts mid-flight, got {from}"
            );
        });

        // Right pane & takeover expand: start opening → toggle halfway back closed.
        shell.update(visual, |shell, cx| {
            shell.reduced_motion = false;
            let key = shell.panel_key(cx);
            shell.panels.toggle_changes(&key);
            let open_w = shell.right_target(cx);
            shell.right_tween = Some(WidthTween::new(0.0, open_w).backdated(elapsed));
            shell.toggle_right_pane(cx);
            let from = shell
                .right_tween
                .expect("right reversal creates a tween")
                .start_value();
            assert!(
                from > 0.0 && from < open_w,
                "right-pane reversal starts mid-flight, got {from}"
            );

            // Expand takeover halfway through opening.
            shell.panels.toggle_changes(&key);
            shell.right_pane_expanded = false;
            let normal_w = shell.right_target(cx);
            shell.right_tween = Some(WidthTween::new(0.0, normal_w).backdated(elapsed));
            shell.toggle_right_pane_expand(cx);
            let from = shell
                .right_tween
                .expect("expand reversal creates a tween")
                .start_value();
            assert!(
                from > 0.0 && from < normal_w,
                "right-pane expand starts mid-flight, got {from}"
            );
        });
    }

    /// The row's "..." affordance opens the same context menu as right-click
    /// — and must not also activate the row (the click stops propagation).
    #[gpui::test]
    fn spaces_row_dots_open_the_context_menu_without_selecting(cx: &mut gpui::TestAppContext) {
        let (_, shell, _dir) = spaces_menu_shell(cx);
        let (_, cx) = cx.add_window_view(|window, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            shell.update(cx, |shell, cx| shell.open_spaces_menu(window, cx));
            SpacesMenuHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.run_until_parked();

        let dots = cx
            .debug_bounds("spaces-menu-more-1")
            .expect("the dots affordance is rendered")
            .center();
        cx.simulate_click(dots, Default::default());
        cx.run_until_parked();

        shell.read_with(cx, |shell, _| {
            let (space_id, _) = shell
                .space_menu
                .get()
                .cloned()
                .expect("the dots open the context menu");
            assert_eq!(space_id, "space-1");
            // A menu trigger, not a row activation: the filter is untouched
            // and the dropdown stays up.
            assert!(shell.settings.space_filter.is_none());
            assert!(shell.spaces_menu.is_open());
        });
    }

    // ---- session rows: pin marker + hover "…" ----

    /// Renders just the session rows (the real render path) so the test can
    /// drive row affordances without the whole sidebar.
    struct RowsHarness {
        shell: Entity<Shell>,
        _observe: Subscription,
    }

    impl Render for RowsHarness {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let theme = Theme::of(cx).clone();
            let rows = self
                .shell
                .update(cx, |shell, cx| shell.render_active_rows(&theme, cx));
            let overlays = self.shell.update(cx, |shell, cx| {
                shell.render_space_overlays(window.viewport_size(), window, cx)
            });
            div()
                .w(px(320.0))
                .h_full()
                .children(rows.into_iter().map(|(_, _, element)| element))
                .children(overlays)
        }
    }

    #[gpui::test]
    fn sidebar_disclosure_state_restores_from_settings(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            cx.set_global(Theme::default());
            let mut seeded = UiSettings::default();
            seeded.sidebar_collapsed_groups = vec!["list:space-1".into()];
            seeded.sidebar_expanded_projects = vec!["space-2".into()];
            crate::settings::init(seeded, dir.path(), cx);
        });
        let state = cx.new(|_| AppState::new());
        let shell = cx.new(|cx| {
            Shell::new(
                state,
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            )
        });

        shell.read_with(cx, |shell, _| {
            assert!(shell.sidebar_collapsed_groups.contains("list:space-1"));
            assert!(shell.sidebar_expanded_projects.contains("space-2"));
        });
    }

    #[gpui::test]
    fn boot_landing_keeps_a_persisted_collapsed_project_collapsed(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            cx.set_global(Theme::default());
            let mut seeded = UiSettings::default();
            seeded.sidebar_collapsed_groups = vec!["list:space-1".into()];
            crate::settings::init(seeded, dir.path(), cx);
        });
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.spaces.push(
                serde_json::from_value(serde_json::json!({
                    "id": "space-1", "deviceId": "test-device",
                    "path": "/tmp/space-1", "createdAt": "2026-09-07T00:00:00Z"
                }))
                .unwrap(),
            );
            let mut project_chat = chat_at("project-chat", 10, 1);
            project_chat.space_id = Some("space-1".into());
            state.apply_chats(vec![project_chat]);
            state
        });
        let shell = cx.new(|cx| {
            Shell::new(
                state.clone(),
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            )
        });
        // The first state notification is the boot landing: the most recent
        // session is selected for the canvas, but that is not a navigation.
        state.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();

        shell.read_with(cx, |shell, cx| {
            assert_eq!(
                shell.state.read(cx).selected_chat.as_deref(),
                Some("project-chat")
            );
            assert!(shell.sidebar_collapsed_groups.contains("list:space-1"));
        });
    }

    #[gpui::test]
    fn project_group_right_click_opens_rename_and_remove_menu(cx: &mut gpui::TestAppContext) {
        let (state, shell, _dir) = spaces_menu_shell(cx);
        state.update(cx, |state, _| {
            let mut project_chat = chat_at("project-chat", 10, 1);
            project_chat.space_id = Some("space-1".into());
            state.chats.push(project_chat);
        });
        let (_, cx) = cx.add_window_view(|_window, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            RowsHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.run_until_parked();

        let header = cx
            .debug_bounds("sidebar-group-list:space-1")
            .expect("the project group is rendered")
            .center();
        cx.simulate_mouse_down(header, MouseButton::Right, Default::default());
        cx.run_until_parked();

        shell.read_with(cx, |shell, _| {
            let (space_id, _) = shell
                .space_menu
                .get()
                .expect("right-click opens the project menu");
            assert_eq!(space_id, "space-1");
            assert!(!shell.sidebar_collapsed_groups.contains("list:space-1"));
        });
        assert!(cx.debug_bounds("space-menu-rename").is_some());
        assert!(cx.debug_bounds("space-menu-delete").is_some());
    }

    #[gpui::test]
    fn project_group_disclosure_tweens_the_visible_body_height(cx: &mut gpui::TestAppContext) {
        let (state, shell, _dir) = spaces_menu_shell(cx);
        state.update(cx, |state, _| {
            let mut project_chat = chat_at("project-chat", 10, 1);
            project_chat.space_id = Some("space-1".into());
            state.chats.push(project_chat);
        });
        let (_, cx) = cx.add_window_view(|_window, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            RowsHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.run_until_parked();

        let open_height = cx
            .debug_bounds("sidebar-disclosure-body-group:list:space-1")
            .expect("the open body is rendered")
            .size
            .height;
        let header = cx
            .debug_bounds("sidebar-group-list:space-1")
            .expect("the project group is rendered")
            .center();
        cx.simulate_click(header, Default::default());
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(90));
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();

        let middle_height = cx
            .debug_bounds("sidebar-disclosure-body-group:list:space-1")
            .expect("the collapsing body stays mounted")
            .size
            .height;
        shell.read_with(cx, |shell, cx| {
            assert!(
                shell.sidebar_collapsed_groups.contains("list:space-1"),
                "the header click starts a collapse"
            );
            assert_eq!(
                crate::settings::current(cx).sidebar_collapsed_groups,
                ["list:space-1".to_string()]
            );
        });
        assert!(
            middle_height < open_height,
            "middle {middle_height:?}, open {open_height:?}"
        );
        assert!(middle_height > px(0.0));

        cx.executor().advance_clock(Duration::from_millis(200));
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();
        let closed_height = cx
            .debug_bounds("sidebar-disclosure-body-group:list:space-1")
            .expect("the collapsed body leaves a zero-height frame")
            .size
            .height;
        assert_eq!(closed_height, px(0.0));
    }

    #[gpui::test]
    fn large_project_folds_sessions_behind_show_more_and_less(cx: &mut gpui::TestAppContext) {
        let (state, shell, _dir) = spaces_menu_shell(cx);
        state.update(cx, |state, _| {
            for index in 0..12 {
                let mut project_chat = chat_at(&format!("project-chat-{index}"), 10 + index, 1);
                project_chat.space_id = Some("space-1".into());
                state.chats.push(project_chat);
            }
        });
        let (_, cx) = cx.add_window_view(|_window, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            RowsHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.run_until_parked();

        let visible_rows = |cx: &mut gpui::VisualTestContext| {
            shell.update(cx, |shell, cx| shell.sidebar_visible_order(cx).len())
        };
        assert_eq!(visible_rows(cx), SIDEBAR_PROJECT_PREVIEW_ROWS);

        let toggle = cx
            .debug_bounds("sidebar-session-toggle-list:space-1")
            .expect("the folded project offers Show more")
            .center();
        cx.simulate_click(toggle, Default::default());
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(400));
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();

        shell.read_with(cx, |shell, cx| {
            assert!(shell.sidebar_expanded_projects.contains("space-1"));
            assert_eq!(
                crate::settings::current(cx).sidebar_expanded_projects,
                ["space-1".to_string()]
            );
        });
        assert_eq!(visible_rows(cx), 12);

        let toggle = cx
            .debug_bounds("sidebar-session-toggle-list:space-1")
            .expect("the expanded project offers Show less")
            .center();
        cx.simulate_click(toggle, Default::default());
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(400));
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();

        shell.read_with(cx, |shell, _| {
            assert!(!shell.sidebar_expanded_projects.contains("space-1"));
        });
        assert_eq!(visible_rows(cx), SIDEBAR_PROJECT_PREVIEW_ROWS);
    }

    #[gpui::test]
    fn selecting_a_hidden_session_reveals_its_project(cx: &mut gpui::TestAppContext) {
        let (state, shell, _dir) = spaces_menu_shell(cx);
        state.update(cx, |state, _| {
            for index in 0..12 {
                let mut project_chat = chat_at(&format!("project-chat-{index}"), 10 + index, 1);
                project_chat.space_id = Some("space-1".into());
                state.chats.push(project_chat);
            }
        });
        let (_, cx) = cx.add_window_view(|_window, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            RowsHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.run_until_parked();

        let order = shell.read_with(cx, |shell, cx| shell.sidebar_order_for(None, cx));
        assert_eq!(order.len(), 12);

        state.update(cx, |state, cx| {
            state.select_chat(Some(order[0].clone()), cx);
        });
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(!shell.sidebar_expanded_projects.contains("space-1"));
        });

        shell.update(cx, |shell, _| {
            shell.sidebar_collapsed_groups.insert("list:space-1".into());
        });
        state.update(cx, |state, cx| {
            state.select_chat(Some(order[10].clone()), cx);
        });
        cx.run_until_parked();

        shell.read_with(cx, |shell, _| {
            assert!(shell.sidebar_expanded_projects.contains("space-1"));
            assert!(!shell.sidebar_collapsed_groups.contains("list:space-1"));
        });
    }

    #[gpui::test]
    fn home_group_does_not_open_space_management_menu(cx: &mut gpui::TestAppContext) {
        let (_, shell, _dir) = view_menu_shell(cx);
        let (_, cx) = cx.add_window_view(|_window, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            RowsHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.run_until_parked();

        let header = cx
            .debug_bounds("sidebar-group-list:home")
            .expect("the Home group is rendered")
            .center();
        cx.simulate_mouse_down(header, MouseButton::Right, Default::default());
        cx.run_until_parked();

        shell.read_with(cx, |shell, _| assert!(shell.space_menu.get().is_none()));
    }

    /// Pinned chats lead the visible order — the user's sort still applies
    /// inside each partition (glossary "Pinned (a chat)").
    #[gpui::test]
    fn pinned_chats_lead_the_visible_order(cx: &mut gpui::TestAppContext) {
        let (state, shell, _dir) = view_menu_shell(cx);
        state.update(cx, |state, _| {
            state
                .chats
                .iter_mut()
                .find(|chat| chat.id == "older")
                .unwrap()
                .pinned = true;
        });
        shell.update(cx, |shell, cx| {
            assert_eq!(
                shell.sidebar_visible_order(cx),
                vec!["older".to_string(), "recent".to_string()]
            );
        });
    }

    /// Pinned rows wear the pin permanently, unpinned rows reveal it with the
    /// rest of the quick actions on hover — and a right-click opens the same
    /// context menu it always did, without selecting the row.
    #[gpui::test]
    fn session_rows_mark_pinned_and_open_the_menu_on_right_click(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        cx.update(|cx| crate::settings::init(UiSettings::default(), data_dir.clone(), cx));
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.workspace_scope = Some(holt_proto::WorkspaceScope::Local);
            state.local_device_id = Some("test-device".into());
            state.spaces.push(home_space());
            let mut plain = chat_at("plain", 10, 1);
            plain.space_id = Some(holt_proto::HOME_SPACE_ID.into());
            let mut pinned = chat_at("kept", 5, 9);
            pinned.pinned = true;
            pinned.space_id = Some(holt_proto::HOME_SPACE_ID.into());
            state.chats.push(plain);
            state.chats.push(pinned);
            state
        });
        let shell = cx.new(|cx| {
            Shell::new(
                state.clone(),
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            )
        });
        let (_, cx) = cx.add_window_view(|_window, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            RowsHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.run_until_parked();

        // The pinned row wears the pin at rest; the unpinned row mounts its
        // quick actions only while hovered.
        assert!(cx.debug_bounds("chat-pin-kept").is_some());
        assert!(cx.debug_bounds("chat-pin-plain").is_none());
        let row_bounds = cx.debug_bounds("chat-plain").expect("the row is rendered");
        let row = row_bounds.center();
        // The title uses the tail the hidden quick actions used to reserve:
        // at rest only the relative time follows it.
        let title = cx.debug_bounds("chat-title-plain").expect("title");
        assert!(row_bounds.right() - title.right() < px(60.0));
        cx.simulate_mouse_move(row, None, Default::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("chat-pin-plain").is_some());

        // A right-click opens the context menu; the row itself is not
        // activated.
        cx.simulate_mouse_down(row, MouseButton::Right, Default::default());
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            let menu = shell.chat_menu.get().expect("a right-click opens the menu");
            assert_eq!(menu.chat_id, "plain");
        });
        state.read_with(cx, |state, _| {
            assert!(state.selected_chat.is_none(), "the row must not activate");
        });
    }

    /// Recent folds a Routine's runs into its latest one, marked with the
    /// run count; ordinary chats are untouched.
    #[gpui::test]
    fn recent_folds_a_routines_runs_into_the_latest(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(Theme::default()));
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().to_path_buf();
        cx.update(|cx| crate::settings::init(UiSettings::default(), data_dir.clone(), cx));
        let run = |id: &str, updated: i64| {
            let mut chat = chat_at(id, updated, updated);
            chat.space_id = Some(holt_proto::HOME_SPACE_ID.into());
            chat.routine_run = Some(holt_proto::RoutineRunMarker {
                routine_id: "r1".into(),
                routine_name: "Daily digest".into(),
                missed_fires: 0,
                manual: false,
            });
            chat
        };
        let state = cx.new(|_| {
            let mut state = AppState::new();
            state.workspace_scope = Some(holt_proto::WorkspaceScope::Local);
            state.local_device_id = Some("test-device".into());
            state.spaces.push(home_space());
            let mut plain = chat_at("plain", 5, 5);
            plain.space_id = Some(holt_proto::HOME_SPACE_ID.into());
            state
                .chats
                .extend([plain, run("run-1", 10), run("run-3", 30), run("run-2", 20)]);
            state
        });
        let shell = cx.new(|cx| {
            Shell::new(
                state.clone(),
                EngineBootConfig {
                    data_dir: std::env::temp_dir(),
                },
                cx,
            )
        });
        let (_, cx) = cx.add_window_view(|_window, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            RowsHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.run_until_parked();

        let order = shell.update(cx, |shell, cx| shell.sidebar_visible_order(cx));
        assert_eq!(order, ["run-3", "plain"]);
        assert!(cx.debug_bounds("chat-run-3").is_some());
        assert!(cx.debug_bounds("chat-run-2").is_none());
        assert!(
            cx.debug_bounds("chat-runs-run-3").is_some(),
            "the count shows"
        );
        assert!(cx.debug_bounds("chat-runs-plain").is_none());

        // Archiving down to one run drops the count.
        state.update(cx, |state, cx| {
            for chat in state.chats.iter_mut() {
                if chat.id == "run-1" || chat.id == "run-2" {
                    chat.archived = true;
                }
            }
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("chat-run-3").is_some());
        assert!(cx.debug_bounds("chat-runs-run-3").is_none());
    }

    #[test]
    fn spaces_filter_icon_distinguishes_filter_from_project_folders() {
        use gpui::AssetSource as _;

        assert_ne!(SPACES_FILTER_ICON, icons::FOLDER);
        assert_eq!(spaces_menu_row_icon(&SpacesMenuRow::All), icons::WIDGET);
        assert_eq!(
            spaces_menu_row_icon(&SpacesMenuRow::Space("space-1".into())),
            icons::FOLDER
        );
        // The Home space filters like a project but never dresses as one.
        assert_eq!(
            spaces_menu_row_icon(&SpacesMenuRow::Space(holt_proto::HOME_SPACE_ID.into())),
            icons::FOLDER_DASHED
        );
        assert_eq!(spaces_menu_row_icon(&SpacesMenuRow::AddSpace), icons::PLUS);
        assert!(
            icons::Assets
                .load(SPACES_FILTER_ICON)
                .expect("asset lookup")
                .is_some()
        );
    }

    #[test]
    fn tree_guide_geometry_covers_visible_project_chats() {
        assert!(sidebar_tree_guide(0, CHAT_ROW_HEIGHT).is_none());
        let one = sidebar_tree_guide(1, CHAT_ROW_HEIGHT).expect("one chat draws a guide");
        assert_eq!(one.line_x, SIDEBAR_TREE_GUIDE_X);
        let first_center_local =
            sidebar_tree_guide_row_center(0, CHAT_ROW_HEIGHT) - SIDEBAR_TREE_GUIDE_TOP;
        assert_eq!(
            first_center_local,
            SIDEBAR_TREE_GUIDE_STEM_HEIGHT + SIDEBAR_DISCLOSURE_BODY_INSET + CHAT_ROW_HEIGHT / 2.0
        );
        assert!(one.start_y < first_center_local - SIDEBAR_TREE_GUIDE_RADIUS);
        let two = sidebar_tree_guide(2, CHAT_ROW_HEIGHT).expect("two chats draw a guide");
        let second_center = sidebar_tree_guide_row_center(1, CHAT_ROW_HEIGHT);
        assert!(second_center - SIDEBAR_TREE_GUIDE_TOP > first_center_local);
        assert_eq!(
            two.branch_end_x,
            SIDEBAR_TREE_GUIDE_X + SIDEBAR_TREE_GUIDE_BRANCH
        );
        assert_eq!(
            SIDEBAR_TREE_GUIDE_BRANCH,
            SIDEBAR_TREE_GUIDE_RADIUS + SIDEBAR_TREE_GUIDE_TAIL
        );
        assert_eq!(
            two.branch_end_x + SIDEBAR_TREE_GUIDE_WASH_GAP,
            SIDEBAR_NESTED_ROW_WASH_INSET
        );

        // Odd device-pixel strokes snap to pixel centres (k + 0.5); even widths
        // snap to pixel boundaries (k.0) so both edges land on whole pixels.
        for scale in [1.0_f32, 1.25, 1.5, 1.75, 2.0, 3.0] {
            let stroke_px = sidebar_tree_guide_stroke_device_px(scale);
            for sample in [16.0_f32, 16.4, 103.0, 103.6] {
                let snapped = snap_sidebar_tree_guide_stroke(sample, scale, stroke_px);
                let left_edge = snapped * scale - stroke_px * 0.5;
                let right_edge = snapped * scale + stroke_px * 0.5;
                assert!(
                    (left_edge - left_edge.round()).abs() < 1e-4,
                    "scale {scale} sample {sample}: left_edge {left_edge}"
                );
                assert!(
                    (right_edge - right_edge.round()).abs() < 1e-4,
                    "scale {scale} sample {sample}: right_edge {right_edge}"
                );
            }
            // The rounded quarter-turn radius also snaps to whole device pixels,
            // so `center_y - start_y` keeps the exact same grid parity as `center_y`.
            let radius = (SIDEBAR_TREE_GUIDE_RADIUS * scale).round().max(1.0) / scale;
            let center_y = snap_sidebar_tree_guide_stroke(103.6, scale, stroke_px);
            let start_y = center_y - radius;
            let start_edge = start_y * scale - stroke_px * 0.5;
            assert!(
                (start_edge - start_edge.round()).abs() < 1e-4,
                "scale {scale}: start_edge {start_edge}"
            );
        }
        assert_eq!(sidebar_tree_guide_stroke_device_px(1.0), 1.0);
        assert_eq!(
            snap_sidebar_tree_guide_stroke(16.0, 1.0, 1.0),
            16.5,
            "1x snaps 1px stroke to pixel centre"
        );
        assert_eq!(sidebar_tree_guide_stroke_device_px(2.0), 2.0);
        assert_eq!(
            snap_sidebar_tree_guide_stroke(16.0, 2.0, 2.0),
            16.0,
            "2x snaps 2-device-px stroke to pixel boundary"
        );
        assert_eq!(sidebar_tree_guide_stroke_device_px(1.5), 1.0);
    }

    #[gpui::test]
    fn expanded_project_shows_tree_guide_and_collapse_hides_it(cx: &mut gpui::TestAppContext) {
        let (state, shell, _dir) = spaces_menu_shell(cx);
        state.update(cx, |state, _| {
            let mut first = chat_at("project-chat-a", 10, 1);
            first.space_id = Some("space-1".into());
            first.title = Some("hi".into());
            first.config = Some(holt_proto::ChatConfig {
                provider: holt_proto::ProviderId("anthropic".into()),
                model: "claude".into(),
                reasoning: None,
                model_options: Default::default(),
                permission_mode: Default::default(),
                scope: Default::default(),
            });
            let mut second = chat_at("project-chat-b", 9, 2);
            second.space_id = Some("space-1".into());
            second.title = Some("working".into());
            let mut pinned = chat_at("pinned-flat", 8, 3);
            pinned.space_id = Some("space-1".into());
            pinned.title = Some("pinned".into());
            pinned.pinned = true;
            state.sessions.push(holt_proto::Session {
                chat_id: "project-chat-b".into(),
                device_id: "test-device".into(),
                status: holt_proto::SessionStatus::Working,
                started_at: Some(Utc::now()),
                updated_at: Utc::now(),
            });
            state.chats.extend([first, second, pinned]);
        });
        let (_, cx) = cx.add_window_view(|_window, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            RowsHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.update(|_, cx| cx.set_reduce_motion(true));
        cx.run_until_parked();

        let guide = cx
            .debug_bounds("sidebar-tree-guide-list:space-1")
            .expect("an expanded project with chats draws the guide");
        let branch_end_x = guide.left() + px(SIDEBAR_TREE_GUIDE_X + SIDEBAR_TREE_GUIDE_BRANCH);
        for (id, row_sel, wash_sel, leading_sel) in [
            (
                "project-chat-a",
                "chat-project-chat-a",
                "chat-wash-project-chat-a",
                "chat-leading-project-chat-a",
            ),
            (
                "project-chat-b",
                "chat-project-chat-b",
                "chat-wash-project-chat-b",
                "chat-leading-project-chat-b",
            ),
        ] {
            let row_bounds = cx
                .debug_bounds(row_sel)
                .expect("the nested chat row is rendered");
            let wash = cx
                .debug_bounds(wash_sel)
                .expect("the nested row wash is rendered");
            let leading = cx
                .debug_bounds(leading_sel)
                .expect("the nested row leading slot is rendered");
            assert!(
                wash.left() > branch_end_x,
                "{id}: nested wash must start past the guide tail"
            );
            assert!(
                wash.left() > row_bounds.left(),
                "{id}: nested wash must not span the full row"
            );
            assert!(
                leading.left() >= wash.left() + px(Theme::SPACE_SM),
                "{id}: leading glyph ({:?}) must sit inside the nested wash ({:?})",
                leading.left(),
                wash.left()
            );
        }
        // Pinned flat rows keep their full-width wash and previous indent.
        let pinned_row = cx
            .debug_bounds("chat-pinned-flat")
            .expect("pinned row is rendered");
        let pinned_leading = cx
            .debug_bounds("chat-leading-pinned-flat")
            .expect("pinned row leading slot is rendered");
        assert!(cx.debug_bounds("chat-wash-pinned-flat").is_none());
        assert!(
            pinned_leading.left() < pinned_row.left() + px(SIDEBAR_NESTED_ROW_WASH_INSET),
            "pinned flat rows keep their compact indent"
        );

        let row = cx
            .debug_bounds("chat-project-chat-a")
            .expect("the nested chat row is rendered")
            .center();
        cx.simulate_click(row, Default::default());
        cx.run_until_parked();
        shell.read_with(cx, |shell, cx| {
            assert_eq!(
                shell.state.read(cx).selected_chat.as_deref(),
                Some("project-chat-a"),
                "the guide overlay must not steal the row click"
            );
        });

        let header = cx
            .debug_bounds("sidebar-group-list:space-1")
            .expect("the project group is rendered")
            .center();
        cx.simulate_click(header, Default::default());
        cx.run_until_parked();
        shell.read_with(cx, |shell, _| {
            assert!(
                shell.sidebar_collapsed_groups.contains("list:space-1"),
                "the header click collapses the project"
            );
        });
        assert!(
            cx.debug_bounds("sidebar-tree-guide-list:space-1").is_none(),
            "a collapsed project hides the guide"
        );
    }

    #[gpui::test]
    fn tree_guide_clips_with_disclosure_and_show_more_animations(cx: &mut gpui::TestAppContext) {
        let (state, shell, _dir) = spaces_menu_shell(cx);
        state.update(cx, |state, _| {
            for index in 0..12 {
                let mut project_chat = chat_at(&format!("project-chat-{index}"), 10 + index, 1);
                project_chat.space_id = Some("space-1".into());
                state.chats.push(project_chat);
            }
        });
        let (_, cx) = cx.add_window_view(|_window, cx| {
            let _observe = cx.observe(&shell, |_, _, cx| cx.notify());
            RowsHarness {
                shell: shell.clone(),
                _observe,
            }
        });
        cx.run_until_parked();

        let preview_body = cx
            .debug_bounds("sidebar-disclosure-body-group:list:space-1")
            .expect("preview body");
        let preview_guide = cx
            .debug_bounds("sidebar-tree-guide-list:space-1")
            .expect("preview guide");
        assert_eq!(preview_guide.bottom(), preview_body.bottom());

        // Show more: guide clips to the growing body instead of painting all 12 branches at once.
        let toggle = cx
            .debug_bounds("sidebar-session-toggle-list:space-1")
            .expect("show more toggle")
            .center();
        cx.simulate_click(toggle, Default::default());
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(90));
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();

        let mid_expand_body = cx
            .debug_bounds("sidebar-disclosure-body-group:list:space-1")
            .expect("mid-expand body");
        let mid_expand_guide = cx
            .debug_bounds("sidebar-tree-guide-list:space-1")
            .expect("mid-expand guide");
        assert_eq!(mid_expand_guide.bottom(), mid_expand_body.bottom());
        assert!(mid_expand_guide.bottom() > preview_guide.bottom());

        cx.executor().advance_clock(Duration::from_millis(200));
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();
        let full_body = cx
            .debug_bounds("sidebar-disclosure-body-group:list:space-1")
            .expect("expanded body");
        let full_guide = cx
            .debug_bounds("sidebar-tree-guide-list:space-1")
            .expect("expanded guide");
        assert_eq!(full_guide.bottom(), full_body.bottom());
        assert!(mid_expand_guide.bottom() < full_guide.bottom());

        // Collapse: guide stays mounted to fade/clip with the body instead of vanishing on frame 0.
        let header = cx
            .debug_bounds("sidebar-group-list:space-1")
            .expect("project header")
            .center();
        cx.simulate_click(header, Default::default());
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(90));
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();

        let mid_collapse_body = cx
            .debug_bounds("sidebar-disclosure-body-group:list:space-1")
            .expect("mid-collapse body");
        let mid_collapse_guide = cx
            .debug_bounds("sidebar-tree-guide-list:space-1")
            .expect("mid-collapse guide stays mounted while animating");
        assert_eq!(mid_collapse_guide.bottom(), mid_collapse_body.bottom());
        assert!(mid_collapse_guide.bottom() < full_guide.bottom());

        // Expand back from closed: guide clips to the opening body.
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();
        cx.simulate_click(header, Default::default());
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(90));
        cx.update(|window, cx| window.simulate_next_frame(cx));
        cx.run_until_parked();

        let mid_reopen_body = cx
            .debug_bounds("sidebar-disclosure-body-group:list:space-1")
            .expect("mid-reopen body");
        let mid_reopen_guide = cx
            .debug_bounds("sidebar-tree-guide-list:space-1")
            .expect("mid-reopen guide");
        assert_eq!(mid_reopen_guide.bottom(), mid_reopen_body.bottom());
        assert!(mid_reopen_guide.bottom() < full_guide.bottom());
    }
}
