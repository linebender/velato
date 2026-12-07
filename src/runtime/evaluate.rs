// Copyright 2026 the Velato Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use super::Composition;
use super::model::{Content, Layer, LayerReference, Shape, TransformComponents};
use super::render::evaluate_paths;
use kurbo::{Affine, PathEl, Point};
use peniko::BlendMode;

/// Nested layer indices, not Lottie IDs; valid only for this composition layout.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct OccurrencePath(pub Vec<usize>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvaluationError {
    NonFiniteTime,
    InvalidStretch(OccurrencePath),
    InvalidTransform(OccurrencePath),
    InvalidParent(OccurrencePath),
    UnresolvedParent { path: OccurrencePath, id: usize },
    ParentCycle(OccurrencePath),
    InvalidMatte(OccurrencePath),
    UnresolvedMatte { path: OccurrencePath, id: usize },
    MatteCycle(OccurrencePath),
    MissingAsset(String),
    PrecompCycle(String),
}

impl std::fmt::Display for EvaluationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnresolvedParent { path, id } => write!(
                f,
                "No parent layer with ind {id} in the composition containing {path:?}"
            ),
            Self::UnresolvedMatte { path, id } => write!(
                f,
                "No matte layer with ind {id} in the composition containing {path:?}"
            ),
            _ => write!(f, "Lottie evaluation failed: {self:?}"),
        }
    }
}
impl std::error::Error for EvaluationError {}

/// One layer instance at a frame. Coordinates are pixels, with Y pointing down.
#[derive(Debug)]
pub struct EvaluatedLayer<'a> {
    pub path: OccurrencePath,
    pub layer: &'a Layer,
    /// Transform-parent index in the containing composition, not a Lottie ID.
    pub parent: Option<usize>,
    /// Matte mode and source index in the containing composition, not a Lottie ID.
    pub matte: Option<(BlendMode, usize)>,
    /// Frame in the containing composition.
    pub frame: f64,
    /// Frame is at or after the layer's in-point and before its out-point.
    pub in_range: bool,
    /// Active in the normal render tree, excluding hidden layers, matte sources, and inactive precomps.
    /// Does not account for opacity or clipping.
    pub visible: bool,
    /// None for matrix-only transforms, whose original components cannot be recovered.
    pub authored_components: Option<TransformComponents>,
    /// Layer-to-parent transform, or layer-to-composition if parentless.
    pub local_transform: Affine,
    /// Places layer coordinates in the main composition, before renderer scaling or positioning.
    pub full_transform: Affine,
    /// Layer's own opacity (1 = fully opaque), excluding parents and enclosing precomps.
    pub opacity: f64,
    /// Layers inside this precomp instance, not layers linked by transform parenting.
    pub children: Vec<EvaluatedLayer<'a>>,
}

impl EvaluatedLayer<'_> {
    /// Returns this layer's paths after moving, scaling, rotating, trimming, and repeating them.
    ///
    /// Coordinates are pixels in the main animation. Hidden and transparent paths are included,
    /// but colors, stroke thickness, masks, and effects are not applied.
    ///
    /// Returns nothing for non-shape layers; for nested animations, query their child layers.
    pub fn evaluated_paths(&self) -> Vec<kurbo::BezPath> {
        match &self.layer.content {
            Content::Shape(shapes) => evaluate_paths(shapes, self.full_transform, self.frame),
            _ => Vec::new(),
        }
    }

    /// Anchor in main-composition pixels; None for matrix-only transforms.
    pub fn anchor(&self) -> Option<Point> {
        self.authored_components
            .map(|c| self.full_transform * c.anchor)
    }

    /// Original shape outlines at this frame, before trimming, repetition, masks, fills, strokes,
    /// or effects. These may differ from the final visible shapes.
    pub fn authored_paths(&self) -> Vec<AuthoredPath> {
        fn collect(
            shapes: &[Shape],
            frame: f64,
            transform: Affine,
            indices: &mut Vec<usize>,
            paths: &mut Vec<AuthoredPath>,
        ) {
            for (index, shape) in shapes.iter().enumerate() {
                indices.push(index);
                match shape {
                    Shape::Geometry(geometry) => {
                        let mut elements = Vec::new();
                        geometry.evaluate(frame, &mut elements);
                        paths.push(AuthoredPath {
                            indices: indices.clone(),
                            elements,
                            transform,
                        });
                    }
                    Shape::Group(children, group) => {
                        let local = group.as_ref().map_or(Affine::IDENTITY, |g| {
                            g.transform.evaluate(frame).into_owned()
                        });
                        collect(children, frame, transform * local, indices, paths);
                    }
                    _ => {}
                }
                indices.pop();
            }
        }
        let mut paths = Vec::new();
        if let Content::Shape(shapes) = &self.layer.content {
            collect(
                shapes,
                self.frame,
                self.full_transform,
                &mut Vec::new(),
                &mut paths,
            );
        }
        paths
    }
}

/// A shape outline before visual modifications, as returned by [`EvaluatedLayer::authored_paths`].
#[derive(Clone, Debug)]
pub struct AuthoredPath {
    /// Runtime array positions through nested groups, not Lottie IDs or JSON positions.
    ///
    /// E.g. `[2, 0, 3]` selects group 2, then group 0 inside it, then shape 3.
    pub indices: Vec<usize>,
    pub elements: Vec<PathEl>,
    pub transform: Affine,
}

#[derive(Debug)]
pub struct EvaluatedComposition<'a> {
    pub(crate) composition: &'a Composition,
    pub layers: Vec<EvaluatedLayer<'a>>,
}

impl EvaluatedComposition<'_> {
    pub fn get(&self, path: &OccurrencePath) -> Option<&EvaluatedLayer<'_>> {
        let mut layers = &self.layers;
        let mut result = None;
        for index in &path.0 {
            let layer = layers.get(*index)?;
            result = Some(layer);
            layers = &layer.children;
        }
        result
    }
}

impl Composition {
    /// Samples layers at a frame without drawing; returns errors for invalid data.
    ///
    /// NOTE: Nested compositions have no size or depth limit.
    pub fn evaluate(&self, frame: f64) -> Result<EvaluatedComposition<'_>, EvaluationError> {
        let layers = evaluate_layers(
            self,
            &self.layers,
            frame,
            Affine::IDENTITY,
            true,
            &mut Vec::new(),
            &mut Vec::new(),
        )?;
        Ok(EvaluatedComposition {
            composition: self,
            layers,
        })
    }
}

#[derive(Clone, Copy)]
enum VisitState {
    Unvisited,
    Visiting,
    Visited,
}

fn dependency_order(
    count: usize,
    dependency: impl Fn(usize) -> Option<usize>,
) -> Result<Vec<usize>, usize> {
    let mut states = vec![VisitState::Unvisited; count];
    let mut stack = Vec::new();
    let mut order = Vec::with_capacity(count);
    for start in 0..count {
        let mut current = Some(start);
        while let Some(index) = current {
            match states[index] {
                VisitState::Visited => break,
                VisitState::Visiting => return Err(index),
                VisitState::Unvisited => {}
            }
            states[index] = VisitState::Visiting;
            stack.push(index);
            current = dependency(index);
        }
        while let Some(index) = stack.pop() {
            states[index] = VisitState::Visited;
            order.push(index);
        }
    }
    Ok(order)
}

fn evaluate_layers<'a>(
    animation: &'a Composition,
    layers: &'a [Layer],
    frame: f64,
    outer: Affine,
    visible: bool,
    prefix: &mut Vec<usize>,
    assets: &mut Vec<String>,
) -> Result<Vec<EvaluatedLayer<'a>>, EvaluationError> {
    if !frame.is_finite() {
        return Err(EvaluationError::NonFiniteTime);
    }
    let mut result = Vec::with_capacity(layers.len());
    for (index, layer) in layers.iter().enumerate() {
        let mut indices = prefix.clone();
        indices.push(index);
        let path = OccurrencePath(indices);
        let parent = match layer.parent {
            Some(LayerReference::Resolved(index)) => {
                if index >= layers.len() {
                    return Err(EvaluationError::InvalidParent(path));
                }
                Some(index)
            }
            Some(LayerReference::Unresolved(id)) => {
                return Err(EvaluationError::UnresolvedParent { path, id });
            }
            None => None,
        };
        let matte = match layer.matte {
            Some((mode, LayerReference::Resolved(index))) => {
                if index >= layers.len() {
                    return Err(EvaluationError::InvalidMatte(path));
                }
                Some((mode, index))
            }
            Some((_, LayerReference::Unresolved(id))) => {
                return Err(EvaluationError::UnresolvedMatte { path, id });
            }
            None => None,
        };
        if matches!(layer.content, Content::Instance { .. })
            && (!layer.stretch.is_finite() || layer.stretch == 0.0)
        {
            return Err(EvaluationError::InvalidStretch(path));
        }
        let authored_components = layer.transform.components(frame);
        let local_transform = authored_components.map_or_else(
            || layer.transform.evaluate(frame).into_owned(),
            TransformComponents::matrix,
        );
        if !local_transform.is_finite() {
            return Err(EvaluationError::InvalidTransform(path));
        }
        let in_range = layer.frames.contains(&frame);
        result.push(EvaluatedLayer {
            path,
            layer,
            parent,
            matte,
            frame,
            in_range,
            visible: visible && in_range && !layer.hidden && !layer.is_matte_source,
            authored_components,
            local_transform,
            full_transform: local_transform,
            opacity: layer.opacity.evaluate(frame) / 100.0,
            children: Vec::new(),
        });
    }
    let parent_order = dependency_order(result.len(), |index| result[index].parent)
        .map_err(|index| EvaluationError::ParentCycle(result[index].path.clone()))?;
    for index in parent_order {
        let parent_transform = result[index]
            .parent
            .map_or(outer, |parent| result[parent].full_transform);
        let transform = parent_transform * result[index].local_transform;
        if !transform.is_finite() {
            return Err(EvaluationError::InvalidTransform(
                result[index].path.clone(),
            ));
        }
        result[index].full_transform = transform;
    }
    dependency_order(result.len(), |index| {
        result[index].matte.map(|(_, source)| source)
    })
    .map_err(|index| EvaluationError::MatteCycle(result[index].path.clone()))?;
    for node in &mut result {
        if let Content::Instance { name, time_remap } = &node.layer.content {
            // Keep existing tm sampling; remap only child content.
            let child_frame = if let Some(tm) = time_remap {
                let sample_frame = frame / node.layer.stretch - node.layer.start_frame;
                if !sample_frame.is_finite() {
                    return Err(EvaluationError::NonFiniteTime);
                }
                tm.evaluate(sample_frame) * animation.frame_rate
            } else {
                frame / node.layer.stretch - node.layer.start_frame / node.layer.stretch
            };
            if !child_frame.is_finite() {
                return Err(EvaluationError::NonFiniteTime);
            }
            if assets.contains(name) {
                return Err(EvaluationError::PrecompCycle(name.clone()));
            }
            let children = animation
                .assets
                .get(name)
                .ok_or_else(|| EvaluationError::MissingAsset(name.clone()))?;
            assets.push(name.clone());
            prefix.push(*node.path.0.last().unwrap());
            node.children = evaluate_layers(
                animation,
                children,
                child_frame,
                node.full_transform,
                node.visible,
                prefix,
                assets,
            )?;
            prefix.pop();
            assets.pop();
        } else if let Content::Image { asset_id } = &node.layer.content
            && !animation.images.contains_key(asset_id)
        {
            return Err(EvaluationError::MissingAsset(asset_id.clone()));
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use crate::Composition;
    use kurbo::Shape as _;

    #[test]
    fn held_paths_keep_all_their_points() {
        // A square held, then a triangle: the square stays whole until then.
        let square = serde_json::json!({ "c": true, "v": [[0, 0], [100, 0], [100, 100], [0, 100]],
            "i": [[0, 0], [0, 0], [0, 0], [0, 0]], "o": [[0, 0], [0, 0], [0, 0], [0, 0]] });
        let triangle = serde_json::json!({ "c": true, "v": [[0, 0], [10, 0], [0, 10]],
            "i": [[0, 0], [0, 0], [0, 0]], "o": [[0, 0], [0, 0], [0, 0]] });
        let json = serde_json::json!({
            "v": "5.7.0", "fr": 30, "ip": 0, "op": 10, "w": 100, "h": 100, "layers": [{
                "ty": 4, "ind": 1, "ip": 0, "op": 10, "st": 0, "sr": 1,
                "ks": { "o": { "a": 0, "k": 100 }, "r": { "a": 0, "k": 0 }, "p": { "a": 0, "k": [0, 0] },
                        "a": { "a": 0, "k": [0, 0] }, "s": { "a": 0, "k": [100, 100] } },
                "shapes": [
                    { "ty": "sh", "ks": { "a": 1, "k": [
                        { "t": 0, "s": [square], "h": 1 }, { "t": 5, "s": [triangle], "h": 1 },
                    ] } },
                    { "ty": "fl", "c": { "a": 0, "k": [1, 0, 0, 1] }, "o": { "a": 0, "k": 100 } },
                ],
            }],
        });
        let composition = Composition::from_json(json).unwrap();
        let area = |frame| {
            let evaluated = composition.evaluate(frame).unwrap();
            evaluated.layers[0].evaluated_paths()[0].area().abs()
        };
        assert!((area(2.0) - 10_000.0).abs() < 1.0, "{}", area(2.0));
        assert!((area(5.0) - 50.0).abs() < 1.0, "{}", area(5.0));
    }
}
