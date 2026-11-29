//! Backlight state and widget rendering.

use crate::icon::BuiltinIcon;
use crate::render::{Bounds, RenderContext};

use super::{
    Command, IconSetting, Msg, ResolvedIcon, ScrollDirection, Tooltip, Widget, WidgetStyle,
    draw_icon_content, measure_icon_content,
};

const DEFAULT_FORMAT: &str = "{icon} {percent}%";

/// One kernel backlight device normalized for display and selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backlight {
    name: String,
    percent: u8,
    max_brightness: u32,
    /// Display name for an external screen (its EDID model); `None` for a
    /// kernel backlight device, which is shown by its kind.
    label: Option<String>,
    external: bool,
}

impl Backlight {
    /// Build a snapshot from the raw brightness values exposed by sysfs.
    pub fn new(name: impl Into<String>, brightness: u32, max_brightness: u32) -> Self {
        let percent = if max_brightness == 0 {
            0
        } else {
            ((brightness.min(max_brightness) as f64 * 100.0) / max_brightness as f64).round() as u8
        };
        Self {
            name: name.into(),
            percent,
            max_brightness,
            label: None,
            external: false,
        }
    }

    /// An external screen controlled over DDC/CI, from its raw VCP values.
    /// `model` is the name its EDID reports, when it has one.
    pub fn external(
        name: impl Into<String>,
        model: Option<String>,
        brightness: u32,
        max_brightness: u32,
    ) -> Self {
        let mut backlight = Self::new(name, brightness, max_brightness);
        backlight.label = model;
        backlight.external = true;
        backlight
    }

    /// Whether this is an external screen rather than a kernel backlight.
    pub fn is_external(&self) -> bool {
        self.external
    }

    /// What the tooltip calls this screen: the external screen's model, its
    /// bus name when the EDID has none, or `Built-in` for a kernel backlight.
    pub fn label(&self) -> &str {
        match (&self.label, self.external) {
            (Some(label), _) => label,
            (None, true) => self.name.strip_prefix("ddc:").unwrap_or(&self.name),
            (None, false) => "Built-in",
        }
    }

    /// Kernel device name, such as `intel_backlight`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Current brightness as a whole percentage.
    pub fn percent(&self) -> u8 {
        self.percent
    }

    /// Raw maximum brightness, used to choose the most capable default device.
    pub fn max_brightness(&self) -> u32 {
        self.max_brightness
    }
}

/// Select a preferred device, falling back to the device with the largest range.
pub fn select_backlight<'a>(
    devices: &'a [Backlight],
    preferred: Option<&str>,
) -> Option<&'a Backlight> {
    preferred
        .and_then(|name| devices.iter().find(|device| device.name == name))
        .or_else(|| devices.iter().max_by_key(|device| device.max_brightness))
}

/// Validate the small formatting language supported by the backlight widget.
pub fn validate_backlight_format(format: &str) -> Result<(), String> {
    super::validate_placeholders(format, &["icon", "percent"])
}

/// A text widget showing and controlling screen brightness: the selected
/// kernel backlight and every external screen that answers DDC/CI.
///
/// The label shows the panel, or the first external screen when there is no
/// panel. A scroll moves every screen together; the tooltip lists them all.
pub struct BacklightWidget {
    bounds: Bounds,
    state: Option<Backlight>,
    externals: Vec<Backlight>,
    tooltip: bool,
    style: WidgetStyle,
    preferred_device: Option<String>,
    format: String,
    /// A user-supplied `{icon}` ramp. `None` selects the built-in seven-step
    /// vector brightness ramp; `Some` is a Waybar-style text override.
    format_icons: Option<Vec<String>>,
    scroll_step: f64,
}

impl BacklightWidget {
    /// Create an empty backlight widget with Waybar-compatible defaults.
    pub fn new(bounds: Bounds) -> Self {
        Self {
            bounds,
            state: None,
            externals: Vec::new(),
            tooltip: true,
            style: WidgetStyle::default(),
            preferred_device: None,
            format: DEFAULT_FORMAT.to_string(),
            format_icons: None,
            scroll_step: 1.0,
        }
    }

    /// Set the resolved visual style.
    pub fn with_style(mut self, style: WidgetStyle) -> Self {
        self.style = style;
        self
    }

    /// Select a kernel backlight device by name.
    pub fn with_device(mut self, device: Option<String>) -> Self {
        self.preferred_device = device;
        self
    }

    /// Set the output format.
    pub fn with_format(mut self, format: Option<String>) -> Self {
        if let Some(format) = format {
            self.format = format;
        }
        self
    }

    /// Set the icon ramp used by `{icon}`, overriding the built-in vector ramp
    /// with a Waybar-style list of text glyphs.
    pub fn with_format_icons(mut self, icons: Option<Vec<String>>) -> Self {
        if let Some(icons) = icons {
            self.format_icons = Some(icons);
        }
        self
    }

    /// Set the percentage changed by one logical scroll step.
    pub fn with_scroll_step(mut self, step: Option<f64>) -> Self {
        if let Some(step) = step {
            self.scroll_step = step;
        }
        self
    }

    /// Set whether hovering shows the tooltip.
    pub fn with_tooltip(mut self, tooltip: Option<bool>) -> Self {
        if let Some(tooltip) = tooltip {
            self.tooltip = tooltip;
        }
        self
    }

    /// Every screen and its brightness, one per line: the panel first.
    pub fn tooltip_text(&self) -> Option<String> {
        if !self.tooltip {
            return None;
        }
        let lines: Vec<String> = self
            .state
            .iter()
            .chain(&self.externals)
            .map(|screen| format!("{}: {}%", screen.label(), screen.percent))
            .collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    /// The screen the label shows: the panel, else the first external screen.
    fn shown(&self) -> Option<&Backlight> {
        self.state.as_ref().or(self.externals.first())
    }

    /// The format template — the icon slot marked by `{icon}`, with `{percent}`
    /// already substituted — or empty while no device is available (so the widget
    /// reserves no slot).
    fn template(&self) -> String {
        let Some(backlight) = self.shown() else {
            return String::new();
        };
        self.format
            .replace("{percent}", &backlight.percent.to_string())
    }

    /// The backlight's icon at `percent`: opted out, a fixed custom string, a
    /// Waybar-style text ramp entry when the user supplied `format-icons`, or the
    /// built-in seven-step vector ramp otherwise.
    fn resolved_icon(&self, percent: u8) -> ResolvedIcon {
        match &self.style.icon {
            IconSetting::None => ResolvedIcon::None,
            IconSetting::Custom(icon) => ResolvedIcon::Text(icon.clone()),
            IconSetting::Default => match &self.format_icons {
                Some(icons) if !icons.is_empty() => {
                    let index = (percent as usize * icons.len()) / 101;
                    ResolvedIcon::Text(icons[index].clone())
                }
                _ => ResolvedIcon::Builtin(BuiltinIcon::Backlight(builtin_level(percent))),
            },
        }
    }
}

/// The seven-step built-in brightness ramp position for a percentage, `0` (off)
/// through `6` (full).
fn builtin_level(percent: u8) -> u8 {
    ((u32::from(percent) * 7) / 101) as u8
}

impl Widget for BacklightWidget {
    fn update(&mut self, msg: &Msg) -> bool {
        match msg {
            Msg::Backlight(devices) => {
                let next = select_backlight(devices, self.preferred_device.as_deref()).cloned();
                if self.state == next {
                    return false;
                }
                self.state = next;
                true
            }
            Msg::ExternalBacklight(screens) => {
                if &self.externals == screens {
                    return false;
                }
                self.externals.clone_from(screens);
                true
            }
            _ => false,
        }
    }

    #[hotpath::measure(impl_type = "BacklightWidget")]
    fn draw(&self, ctx: &mut RenderContext) {
        if let Some(backlight) = self.shown() {
            draw_icon_content(
                ctx,
                &self.style,
                self.bounds,
                &self.resolved_icon(backlight.percent),
                &self.template(),
                self.style.base_colors(),
            );
        }
    }

    #[hotpath::measure(impl_type = "BacklightWidget")]
    fn measure(&self, ctx: &mut RenderContext, _height: u32) -> u32 {
        match self.shown() {
            Some(backlight) => measure_icon_content(
                ctx,
                &self.style,
                &self.resolved_icon(backlight.percent),
                &self.template(),
            ),
            None => 0,
        }
    }

    fn bounds(&self) -> Bounds {
        self.bounds
    }

    fn set_bounds(&mut self, bounds: Bounds) {
        self.bounds = bounds;
    }

    fn on_scroll(&self, px: u32, py: u32, direction: ScrollDirection) -> Option<Command> {
        let b = self.bounds;
        if px < b.x || px >= b.x + b.width || py < b.y || py >= b.y + b.height {
            return None;
        }
        let device = self.shown()?;
        Some(Command::AdjustBacklight {
            device: device.name.clone(),
            direction,
            step: self.scroll_step,
        })
    }

    fn tooltip_at(&self, px: u32, py: u32) -> Option<Tooltip> {
        let b = self.bounds;
        if px < b.x || px >= b.x + b.width || py < b.y || py >= b.y + b.height {
            return None;
        }
        Some(Tooltip {
            text: self.tooltip_text()?,
            bounds: self.bounds,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widget::{IconSetting, Widget};

    fn devices() -> Msg {
        Msg::Backlight(vec![
            Backlight::new("acpi_video0", 5, 10),
            Backlight::new("intel_backlight", 300, 1000),
        ])
    }

    #[test]
    fn raw_brightness_is_clamped_and_rounded() {
        assert_eq!(Backlight::new("panel", 424, 1000).percent(), 42);
        assert_eq!(Backlight::new("panel", 2000, 1000).percent(), 100);
        assert_eq!(Backlight::new("panel", 1, 0).percent(), 0);
    }

    #[test]
    fn preferred_device_wins_and_missing_preference_falls_back() {
        let values = match devices() {
            Msg::Backlight(values) => values,
            _ => unreachable!(),
        };
        assert_eq!(
            select_backlight(&values, Some("acpi_video0")).map(Backlight::name),
            Some("acpi_video0")
        );
        assert_eq!(
            select_backlight(&values, Some("missing")).map(Backlight::name),
            Some("intel_backlight")
        );
    }

    #[test]
    fn a_custom_format_icons_ramp_is_a_text_override() {
        let mut widget = BacklightWidget::new(Bounds::new(0, 0, 200, 32))
            .with_format(Some("{icon} {percent}%".to_string()))
            .with_format_icons(Some(vec!["low".into(), "mid".into(), "high".into()]));
        widget.update(&Msg::Backlight(vec![Backlight::new("panel", 50, 100)]));
        assert_eq!(widget.template(), "{icon} 50%");
        assert_eq!(widget.resolved_icon(50), ResolvedIcon::Text("mid".into()));
        assert_eq!(widget.resolved_icon(100), ResolvedIcon::Text("high".into()));
    }

    #[test]
    fn defaults_use_the_builtin_seven_step_ramp() {
        let mut widget = BacklightWidget::new(Bounds::new(0, 0, 200, 32));
        widget.update(&Msg::Backlight(vec![Backlight::new("panel", 30, 100)]));
        assert_eq!(widget.template(), "{icon} 30%");
        assert_eq!(
            widget.resolved_icon(0),
            ResolvedIcon::Builtin(BuiltinIcon::Backlight(0))
        );
        assert_eq!(
            widget.resolved_icon(100),
            ResolvedIcon::Builtin(BuiltinIcon::Backlight(6))
        );
    }

    #[test]
    fn style_icon_override_and_none_take_precedence() {
        let mut widget = BacklightWidget::new(Bounds::new(0, 0, 200, 32))
            .with_format(Some("{icon}:{percent}".to_string()))
            .with_style(WidgetStyle {
                icon: IconSetting::Custom("fixed".into()),
                ..WidgetStyle::default()
            });
        widget.update(&Msg::Backlight(vec![Backlight::new("panel", 50, 100)]));
        assert_eq!(widget.template(), "{icon}:50");
        assert_eq!(widget.resolved_icon(50), ResolvedIcon::Text("fixed".into()));
        widget.style.icon = IconSetting::None;
        assert_eq!(widget.resolved_icon(50), ResolvedIcon::None);
    }

    #[test]
    fn scroll_inside_emits_adjustment_for_selected_device() {
        let mut widget =
            BacklightWidget::new(Bounds::new(10, 0, 100, 32)).with_scroll_step(Some(2.5));
        widget.update(&devices());
        assert_eq!(
            widget.on_scroll(20, 10, ScrollDirection::Increase),
            Some(Command::AdjustBacklight {
                device: "intel_backlight".into(),
                direction: ScrollDirection::Increase,
                step: 2.5,
            })
        );
        assert_eq!(widget.on_scroll(0, 10, ScrollDirection::Increase), None);
    }

    fn externals() -> Msg {
        Msg::ExternalBacklight(vec![
            Backlight::external("ddc:i2c-18", Some("MSI MAG".into()), 25, 100),
            Backlight::external("ddc:i2c-19", None, 50, 100),
        ])
    }

    #[test]
    fn external_screens_alone_show_and_scroll_the_first_one() {
        let mut widget = BacklightWidget::new(Bounds::new(0, 0, 100, 32));
        assert!(widget.update(&externals()));
        assert_eq!(widget.template(), "{icon} 25%");
        assert_eq!(
            widget.on_scroll(10, 10, ScrollDirection::Decrease),
            Some(Command::AdjustBacklight {
                device: "ddc:i2c-18".into(),
                direction: ScrollDirection::Decrease,
                step: 1.0,
            })
        );
    }

    #[test]
    fn the_panel_keeps_the_label_and_external_screens_join_the_tooltip() {
        let mut widget = BacklightWidget::new(Bounds::new(0, 0, 100, 32));
        widget.update(&Msg::Backlight(vec![Backlight::new(
            "intel_backlight",
            80,
            100,
        )]));
        assert!(widget.update(&externals()));
        assert_eq!(widget.template(), "{icon} 80%");
        assert_eq!(
            widget.tooltip_text().as_deref(),
            Some("Built-in: 80%\nMSI MAG: 25%\ni2c-19: 50%")
        );
        assert_eq!(
            widget.on_scroll(10, 10, ScrollDirection::Increase),
            Some(Command::AdjustBacklight {
                device: "intel_backlight".into(),
                direction: ScrollDirection::Increase,
                step: 1.0,
            })
        );
        // The same screens again change nothing.
        assert!(!widget.update(&externals()));
    }

    #[test]
    fn tooltip_can_be_turned_off_and_is_absent_without_screens() {
        let widget = BacklightWidget::new(Bounds::new(0, 0, 100, 32));
        assert_eq!(widget.tooltip_text(), None);
        let mut widget = widget.with_tooltip(Some(false));
        widget.update(&externals());
        assert_eq!(widget.tooltip_text(), None);
        assert_eq!(widget.tooltip_at(10, 10), None);
    }

    #[test]
    fn invalid_formats_are_rejected() {
        assert!(validate_backlight_format("{icon} {percent}%").is_ok());
        assert!(validate_backlight_format("{wat}").is_err());
        assert!(validate_backlight_format("{percent").is_err());
        assert!(validate_backlight_format("percent}").is_err());
    }
}
