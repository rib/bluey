//! Publish the current set of touch targets to the emulator runner.
use std::collections::BTreeMap;

#[derive(Default)]
pub struct Controls {
    current: BTreeMap<String, (i32, i32)>,
    previous: BTreeMap<String, (i32, i32)>,
}

impl Controls {
    pub fn record(&mut self, name: impl Into<String>, button: &egui::Response) {
        if button.enabled() && button.interact_rect.is_positive() {
            let pos = button.interact_rect.center() * button.ctx.pixels_per_point();
            self.current
                .insert(name.into(), (pos.x.round() as i32, pos.y.round() as i32));
        }
    }

    // Report one complete layout, including removals. The spinner repaints
    // continuously, so emitting every frame would quickly fill logcat.
    pub fn finish(&mut self, ctx: &egui::Context) {
        if !ctx.will_discard() && ctx.input(|i| i.focused) && self.current != self.previous {
            tracing::info!(
                "BLUEY_TEST controls {}",
                serde_json::to_string(&self.current).unwrap()
            );
            std::mem::swap(&mut self.current, &mut self.previous);
        }
        self.current.clear();
    }
}
