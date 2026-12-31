// Copyright 2026 the Velato Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use super::{RenderSink, Renderer};
use crate::model::{ImageAsset, fixed};
use crate::{Composition, EvaluationError, FilterEffect, FilterLayerResult};
use kurbo::{Affine, PathEl, Shape};
use peniko::{Style, StyleRef};
use std::ops::Range;

const MAX_PATH_ELEMENTS: usize = 65_536;
const MAX_COMMANDS: usize = 4_096;
const MAX_LAYER_NAME_BYTES: usize = 256;

/// One frame of an animation, recorded by [`Renderer::try_prepare`] so it can be drawn many times.
///
/// Drawing it again skips evaluating the animation. It owns everything it draws, so it can outlive
/// the composition and renderer and be shared between threads.
///
/// Two scenes that compare equal draw the same.
#[derive(Debug, PartialEq)]
pub struct PreparedScene {
    commands: Vec<Command>,
    elements: Vec<PathEl>,
}

impl PreparedScene {
    /// Draws the recorded frame into `sink`.
    ///
    /// The sink receives the same calls as with [`Renderer::try_append`], except that every shape,
    /// including rectangles, arrives as path elements.
    pub fn append(&self, sink: &mut impl RenderSink) {
        self.append_inner(sink, |recorded| recorded);
    }

    /// Draws the recorded frame into `sink` with `transform` applied to the whole frame.
    ///
    /// This is in addition to the transform passed to [`Renderer::try_prepare`].
    pub fn append_with_transform(&self, sink: &mut impl RenderSink, transform: Affine) {
        if transform == Affine::IDENTITY {
            self.append(sink);
        } else {
            self.append_inner(sink, |recorded| transform * recorded);
        }
    }

    fn append_inner(&self, sink: &mut impl RenderSink, transform: impl Fn(Affine) -> Affine) {
        for command in &self.commands {
            match command {
                Command::Layer(blend, alpha, recorded, range) => sink.push_layer(
                    *blend,
                    *alpha,
                    transform(*recorded),
                    &&self.elements[range.clone()],
                ),
                Command::Clip(recorded, range) => {
                    sink.push_clip_layer(transform(*recorded), &&self.elements[range.clone()]);
                }
                Command::Pop => sink.pop_layer(),
                Command::Draw(style, recorded, brush, range) => sink.draw(
                    style.as_ref().into(),
                    transform(*recorded),
                    brush,
                    &&self.elements[range.clone()],
                ),
                Command::Begin(name, index) => sink.begin_layer_group(name, *index),
                Command::End => sink.end_layer_group(),
            }
        }
    }
}

impl Renderer {
    /// Records a frame so it can be drawn repeatedly without evaluating it again.
    ///
    /// `frame`, `transform` and `alpha` work as in [`Self::try_append`].
    ///
    /// `tolerance` is the accuracy used when converting shapes to paths, and must be finite and
    /// greater than zero.
    ///
    /// Returns `Ok(None)` if the frame can't be recorded; draw it with [`Self::try_append`] instead.
    /// This happens when `tolerance` is invalid, or when the frame:
    ///
    /// - draws an image or uses a filter
    /// - has more than 65,536 path elements or 4,096 drawing commands
    /// - has a layer name longer than 256 bytes
    ///
    /// These limits cap the size of the recording, not the time or memory spent evaluating the
    /// animation, so they don't make untrusted files safe to load.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use kurbo::Affine;
    /// use velato::{Composition, EvaluationError, RenderSink, Renderer};
    /// fn example(
    ///     renderer: &mut Renderer,
    ///     animation: &Composition,
    ///     sink: &mut impl RenderSink,
    /// ) -> Result<(), EvaluationError> {
    ///     // Record frame 10. Nothing is drawn yet.
    ///     let recorded = renderer.try_prepare(animation, 10.0, Affine::IDENTITY, 1.0, 0.1)?;
    ///
    ///     // Draw the recording, now or later, without evaluating the animation again.
    ///     if let Some(scene) = recorded {
    ///         scene.append(sink);
    ///     }
    ///     Ok(())
    /// }
    /// ```
    pub fn try_prepare(
        &mut self,
        animation: &Composition,
        frame: f64,
        transform: Affine,
        alpha: f64,
        tolerance: f64,
    ) -> Result<Option<PreparedScene>, EvaluationError> {
        let evaluated = animation.evaluate(frame)?;
        if !tolerance.is_finite() || tolerance <= 0.0 {
            return Ok(None);
        }
        let mut sink = RecordingSink {
            scene: PreparedScene {
                commands: Vec::new(),
                elements: Vec::new(),
            },
            tolerance,
            rejected: false,
        };
        self.append_evaluated(&evaluated, transform, alpha, &mut sink);
        Ok((!sink.rejected).then_some(sink.scene))
    }
}

#[derive(Debug, PartialEq)]
enum Command {
    Layer(peniko::BlendMode, f32, Affine, Range<usize>),
    Clip(Affine, Range<usize>),
    Pop,
    Draw(Box<Style>, Affine, fixed::Brush, Range<usize>),
    Begin(String, usize),
    End,
}

struct RecordingSink {
    scene: PreparedScene,
    tolerance: f64,
    rejected: bool,
}

impl RecordingSink {
    fn has_capacity(&mut self) -> bool {
        if self.scene.commands.len() >= MAX_COMMANDS {
            self.rejected = true;
        }
        !self.rejected
    }

    fn push(&mut self, command: impl FnOnce() -> Command) {
        if self.has_capacity() {
            self.scene.commands.push(command());
        }
    }

    fn path(&mut self, shape: &impl Shape) -> Option<Range<usize>> {
        if !self.has_capacity() {
            return None;
        }
        let start = self.scene.elements.len();
        for element in shape.path_elements(self.tolerance) {
            if self.scene.elements.len() >= MAX_PATH_ELEMENTS {
                self.rejected = true;
                return None;
            }
            self.scene.elements.push(element);
        }
        Some(start..self.scene.elements.len())
    }
}

impl RenderSink for RecordingSink {
    fn push_layer(
        &mut self,
        blend: impl Into<peniko::BlendMode>,
        alpha: f32,
        transform: Affine,
        shape: &impl Shape,
    ) {
        if let Some(path) = self.path(shape) {
            self.push(|| Command::Layer(blend.into(), alpha, transform, path));
        }
    }

    fn push_clip_layer(&mut self, transform: Affine, shape: &impl Shape) {
        if let Some(path) = self.path(shape) {
            self.push(|| Command::Clip(transform, path));
        }
    }

    fn pop_layer(&mut self) {
        self.push(|| Command::Pop);
    }

    fn draw(
        &mut self,
        style: StyleRef<'_>,
        transform: Affine,
        brush: &fixed::Brush,
        shape: &impl Shape,
    ) {
        if matches!(brush, fixed::Brush::Image(_)) {
            self.rejected = true;
            return;
        }
        if let Some(path) = self.path(shape) {
            self.push(|| Command::Draw(Box::new(style.to_owned()), transform, brush.clone(), path));
        }
    }

    fn draw_image(&mut self, _: &ImageAsset, _: Affine, _: f64) {
        self.rejected = true;
    }

    fn push_filter(&mut self, _: Affine, _: &FilterEffect) -> FilterLayerResult {
        self.rejected = true;
        FilterLayerResult::Unsupported
    }

    fn begin_layer_group(&mut self, name: &str, index: usize) {
        if name.len() > MAX_LAYER_NAME_BYTES {
            self.rejected = true;
        }
        self.push(|| Command::Begin(name.to_owned(), index));
    }

    fn end_layer_group(&mut self) {
        self.push(|| Command::End);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Logs every sink call with its transform and path elements.
    #[derive(Default)]
    struct Log(Vec<String>);

    impl RenderSink for Log {
        fn push_layer(
            &mut self,
            blend: impl Into<peniko::BlendMode>,
            alpha: f32,
            transform: Affine,
            shape: &impl Shape,
        ) {
            let path: Vec<_> = shape.path_elements(0.1).collect();
            self.0.push(format!(
                "layer {:?} {alpha} {transform:?} {path:?}",
                blend.into()
            ));
        }

        fn push_clip_layer(&mut self, transform: Affine, shape: &impl Shape) {
            let path: Vec<_> = shape.path_elements(0.1).collect();
            self.0.push(format!("clip {transform:?} {path:?}"));
        }

        fn pop_layer(&mut self) {
            self.0.push("pop".into());
        }

        fn draw(
            &mut self,
            style: StyleRef<'_>,
            transform: Affine,
            brush: &fixed::Brush,
            shape: &impl Shape,
        ) {
            let path: Vec<_> = shape.path_elements(0.1).collect();
            let style = match style {
                StyleRef::Fill(rule) => format!("fill {rule:?}"),
                StyleRef::Stroke(stroke) => format!("stroke {}", stroke.width),
            };
            self.0
                .push(format!("{style} {transform:?} {brush:?} {path:?}"));
        }

        fn draw_image(&mut self, _: &ImageAsset, _: Affine, _: f64) {
            self.0.push("image".into());
        }

        fn begin_layer_group(&mut self, name: &str, index: usize) {
            self.0.push(format!("begin {name} {index}"));
        }

        fn end_layer_group(&mut self) {
            self.0.push("end".into());
        }
    }

    fn transform() -> serde_json::Value {
        serde_json::json!({
            "a": { "a": 0, "k": [0, 0] },
            "p": { "a": 0, "k": [10, 20] },
            "s": { "a": 0, "k": [100, 100] },
            "r": { "a": 0, "k": 0 },
            "o": { "a": 0, "k": 100 }
        })
    }

    fn shapes() -> Composition {
        Composition::from_json(serde_json::json!({
            "v": "5.5.2", "fr": 60, "ip": 0, "op": 60, "w": 100, "h": 100,
            "layers": [{
                "ty": 4, "nm": "box", "ind": 1, "ip": 0, "op": 60, "st": 0,
                "ks": transform(),
                "shapes": [
                    { "ty": "rc", "p": { "a": 0, "k": [0, 0] }, "s": { "a": 0, "k": [20, 10] },
                      "r": { "a": 0, "k": 0 } },
                    { "ty": "st", "c": { "a": 0, "k": [0, 0, 1, 1] }, "o": { "a": 0, "k": 100 },
                      "w": { "a": 0, "k": 2 }, "lc": 1, "lj": 1 },
                    { "ty": "fl", "c": { "a": 0, "k": [1, 0, 0, 1] }, "o": { "a": 0, "k": 100 }, "r": 2 }
                ]
            }]
        }))
        .unwrap()
    }

    #[test]
    fn replay_matches_direct_rendering() {
        let animation = shapes();
        let transform = Affine::translate((3.0, 4.0));
        let mut direct = Log::default();
        Renderer::new().append(&animation, 0.0, transform, 1.0, &mut direct);

        let prepared = Renderer::new()
            .try_prepare(&animation, 0.0, transform, 1.0, 0.1)
            .unwrap()
            .unwrap();
        let mut replayed = Log::default();
        prepared.append(&mut replayed);
        assert!(direct.0.iter().any(|call| call.starts_with("stroke ")));
        assert!(direct.0.iter().any(|call| call.starts_with("fill EvenOdd")));
        assert_eq!(direct.0, replayed.0);

        // Replaying twice appends twice.
        prepared.append(&mut replayed);
        assert_eq!(replayed.0.len(), 2 * direct.0.len());
    }

    #[test]
    fn instance_transform_prefixes_the_recorded_transform() {
        let animation = shapes();
        let instance = Affine::translate((3.0, 4.0));
        let mut direct = Log::default();
        Renderer::new().append(&animation, 0.0, instance, 1.0, &mut direct);

        let prepared = Renderer::new()
            .try_prepare(&animation, 0.0, Affine::IDENTITY, 1.0, 0.1)
            .unwrap()
            .unwrap();
        let mut replayed = Log::default();
        prepared.append_with_transform(&mut replayed, instance);
        assert_eq!(direct.0, replayed.0);
    }

    #[test]
    fn invalid_tolerance_and_images_reject_preparation() {
        let mut renderer = Renderer::new();
        for tolerance in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let prepared = renderer.try_prepare(&shapes(), 0.0, Affine::IDENTITY, 1.0, tolerance);
            assert!(prepared.unwrap().is_none());
        }

        let image = Composition::from_json(serde_json::json!({
            "v": "5.5.2", "fr": 60, "ip": 0, "op": 60, "w": 100, "h": 100,
            "assets": [{ "id": "texture", "w": 4, "h": 4, "u": "i/", "p": "t.png", "e": 0 }],
            "layers": [{
                "ty": 2, "ind": 1, "ip": 0, "op": 60, "st": 0, "refId": "texture",
                "ks": transform()
            }]
        }))
        .unwrap();
        let prepared = renderer.try_prepare(&image, 0.0, Affine::IDENTITY, 1.0, 0.1);
        assert!(prepared.unwrap().is_none());
    }

    #[test]
    fn evaluation_errors_take_precedence() {
        let prepared = Renderer::new().try_prepare(&shapes(), f64::NAN, Affine::IDENTITY, 1.0, 0.0);
        assert!(prepared.is_err());
    }
}
