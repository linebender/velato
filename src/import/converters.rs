// Copyright 2024 the Velato Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use super::builders::{setup_layer_base, setup_precomp_layer, setup_shape_layer};
use super::defaults::{
    FLOAT_VALUE_ONE_HUNDRED, FLOAT_VALUE_ZERO, MULTIDIM_ONE_HUNDRED, POSITION_ZERO,
};
use crate::import::builders::LayerSetupParams;
use crate::runtime::model::animated::{self, Position};
use crate::runtime::model::{
    self, Content, Draw, Easing, EasingHandle, GroupTransform, Layer, RepeaterComposite,
    SpatialKeyframe, SpatialPosition, SplineToPath, Time, Tween, Value,
};
use crate::runtime::{self};
use crate::schema::animated_properties::keyframe_bezier_handle::{
    KeyframeBezierHandle, KeyframeComponent,
};
use crate::schema::animated_properties::multi_dimensional::MultiDimensional;
use crate::schema::animated_properties::split_vector::SplitVector;
use crate::schema::constants::gradient_type::GradientType;
use crate::schema::shapes::AnyShape;
use crate::schema::{helpers::int_boolean::BoolInt, layers::AnyLayer};
use crate::{Composition, schema};
use kurbo::{Cap, Join, Point, Size, Vec2};
use peniko::{BlendMode, Color, Mix};
use std::collections::HashMap;

fn process_layers(source_layers: &[AnyLayer], idmap: &mut HashMap<usize, usize>) -> Vec<Layer> {
    idmap.clear();

    let mut converted: Vec<(Layer, usize, Option<BlendMode>, Option<usize>)> = vec![];

    for layer in source_layers {
        if let Some((layer, id, matte_mode, matte_layer_index)) = conv_layer(layer) {
            let index = converted.len();
            idmap.insert(id, index);
            converted.push((layer, id, matte_mode, matte_layer_index));
        }
    }

    let resolve = |id| {
        idmap.get(&id).copied().map_or(
            model::LayerReference::Unresolved(id),
            model::LayerReference::Resolved,
        )
    };

    let mut layers: Vec<Layer> = Vec::with_capacity(converted.len());

    for (idx, (mut layer, _id, matte_mode, explicit_matte_index)) in
        converted.into_iter().enumerate()
    {
        if let Some(model::LayerReference::Unresolved(id)) = layer.parent {
            layer.parent = Some(resolve(id));
        }

        if let Some(matte_mode) = matte_mode.filter(|mode| *mode != Mix::Normal.into()) {
            let matte_layer_idx = if let Some(explicit_idx) = explicit_matte_index {
                Some(resolve(explicit_idx))
            } else {
                idx.checked_sub(1).map(model::LayerReference::Resolved)
            };

            if let Some(matte_idx) = matte_layer_idx {
                layer.matte = Some((matte_mode, matte_idx));
            }
        }

        layers.push(layer);
    }

    // A layer's matte source is selected by `tp`, or defaults to the preceding layer when `tt`
    // enables a matte. The source need not be marked `td` for this selection. Treat resolved
    // sources as matte-only to avoid drawing their content separately.
    //
    // This matches ThorVG (also used by dotLottie-web), which marks resolved sources as matte-only
    // regardless of `td`, the Lottie docs do not state this explicitly.
    for index in 0..layers.len() {
        if let Some((_, model::LayerReference::Resolved(source))) = layers[index].matte {
            layers[source].is_matte_source = true;
        }
    }

    layers
}

pub fn conv_animation(source: schema::Animation) -> Result<Composition, crate::Error> {
    if !source.frame_rate.is_finite() || source.frame_rate <= 0.0 {
        return Err(crate::Error::InvalidFrameRate(source.frame_rate));
    }
    let mut target = Composition {
        frames: source.in_point..source.out_point,
        frame_rate: source.frame_rate,
        width: source.width,
        height: source.height,
        assets: Default::default(),
        images: Default::default(),
        layers: Default::default(),
    };

    // Collect assets and layers
    let mut idmap: HashMap<usize, usize> = HashMap::default();

    if let Some(assets) = source.assets {
        for asset in assets {
            match asset {
                schema::assets::AnyAsset::Precomposition(precomp) => {
                    let layers = process_layers(&precomp.composition.layers, &mut idmap);
                    target.assets.insert(precomp.asset.id.clone(), layers);
                }
                schema::assets::AnyAsset::Image(image) => {
                    let file = image.file_asset;
                    let id = file.asset.id;
                    target.images.insert(
                        id.clone(),
                        model::ImageAsset {
                            id,
                            width: image.width,
                            height: image.height,
                            directory: file.dir,
                            file_name: file.file_name,
                            embedded: file.embedded == Some(BoolInt::True),
                        },
                    );
                }
            }
        }
    }

    target.layers = process_layers(&source.composition.layers, &mut idmap);

    Ok(target)
}

pub fn conv_layer(source: &AnyLayer) -> Option<(Layer, usize, Option<BlendMode>, Option<usize>)> {
    let mut layer = Layer {
        hidden: is_layer_hidden(source),
        ..Layer::default()
    };

    let params = match source {
        AnyLayer::Null(null_layer) => setup_layer_base(&null_layer.visual_layer, &mut layer),
        AnyLayer::Precomposition(precomp_layer) => {
            let params = setup_precomp_layer(precomp_layer, &mut layer);
            let name = precomp_layer.ref_id.clone();
            let time_remap = precomp_layer.time_remap.as_ref().map(conv_scalar);
            layer.content = Content::Instance { name, time_remap };
            params
        }
        AnyLayer::Shape(shape_layer) => {
            let params = setup_shape_layer(shape_layer, &mut layer);
            let mut shapes = vec![];
            for shape in &shape_layer.shapes {
                if let Some(shape) = conv_shape(shape) {
                    shapes.push(shape);
                }
            }
            layer.content = Content::Shape(shapes);
            params
        }
        AnyLayer::Solid(solid_color_layer) => {
            setup_layer_base(&solid_color_layer.visual_layer, &mut layer)
        }
        AnyLayer::Image(image_layer) => {
            let params = setup_layer_base(&image_layer.visual_layer, &mut layer);
            layer.content = Content::Image {
                asset_id: image_layer.ref_id.clone(),
            };
            params
        }
    };

    {
        let visual = match source {
            AnyLayer::Null(l) => &l.visual_layer,
            AnyLayer::Precomposition(l) => &l.visual_layer,
            AnyLayer::Shape(l) => &l.visual_layer,
            AnyLayer::Solid(l) => &l.visual_layer,
            AnyLayer::Image(l) => &l.visual_layer,
        };
        for effect in visual.effects.iter().flatten() {
            if effect.get("en").is_some_and(|enabled| {
                enabled.as_bool() == Some(false) || enabled.as_u64() == Some(0)
            }) {
                continue;
            }
            if let Some(effect) = conv_layer_effect(effect) {
                layer.effects.push(effect);
            } else {
                layer.unsupported_effects.push(model::UnsupportedEffect {
                    name: effect
                        .get("nm")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    effect_type: effect.get("ty").and_then(serde_json::Value::as_u64),
                });
            }
        }
    }

    let LayerSetupParams {
        layer_index: id,
        matte_mode,
        matte_layer_index,
    } = params;

    Some((layer, id, matte_mode, matte_layer_index))
}

fn conv_layer_effect(effect: &serde_json::Value) -> Option<model::LayerEffect> {
    let parameters = effect.get("ef")?.as_array()?;
    let scalar = |index: usize| {
        let value = parameters.get(index)?.get("v")?;
        let value =
            serde_json::from_value::<schema::animated_properties::value::FloatValue>(value.clone())
                .ok()?;
        Some(conv_scalar(&value))
    };
    let color = |index: usize| {
        let value = parameters.get(index)?.get("v")?;
        let value = serde_json::from_value::<schema::animated_properties::color_value::ColorValue>(
            value.clone(),
        )
        .ok()?;
        Some(conv_color(&value))
    };
    Some(match effect.get("ty")?.as_u64()? {
        29 => model::LayerEffect::GaussianBlur {
            blurriness: scalar(0)?,
            dimensions: scalar(1).unwrap_or(Value::Fixed(1.0)),
            wrap: scalar(2).unwrap_or(Value::Fixed(0.0)),
        },
        25 => model::LayerEffect::DropShadow {
            color: color(0)?,
            opacity: scalar(1)?,
            angle: scalar(2)?,
            distance: scalar(3)?,
            softness: scalar(4)?,
        },
        21 => model::LayerEffect::Fill {
            color: color(2)?,
            opacity: scalar(6)?,
        },
        20 => model::LayerEffect::Tint {
            black: color(0)?,
            white: color(1)?,
            amount: scalar(2)?,
        },
        _ => return None,
    })
}

fn is_layer_hidden(source: &AnyLayer) -> bool {
    let hidden = match source {
        AnyLayer::Null(l) => l.visual_layer.layer.hidden,
        AnyLayer::Precomposition(l) => l.visual_layer.layer.hidden,
        AnyLayer::Shape(l) => l.visual_layer.layer.hidden,
        AnyLayer::Solid(l) => l.visual_layer.layer.hidden,
        AnyLayer::Image(l) => l.visual_layer.layer.hidden,
    };
    hidden == Some(true)
}

pub fn conv_transform(
    value: &schema::helpers::transform::Transform,
) -> (runtime::model::Transform, Value<f64>) {
    let rotation_in = match &value.rotation {
        Some(any_trans) => match any_trans {
            schema::helpers::transform::AnyTransformR::Rotation(float_value) => float_value,
            // todo: need to actually handle split rotations
            schema::helpers::transform::AnyTransformR::SplitRotation { .. } => todo!(),
        },
        None => &FLOAT_VALUE_ZERO,
    };

    let position = match &value.position {
        schema::helpers::transform::AnyTransformP::Position(position) => conv_pos_point(position),
        schema::helpers::transform::AnyTransformP::SplitPosition(SplitVector { x, y, .. }) => {
            Position::SplitValues((conv_scalar(x), conv_scalar(y)))
        }
    };

    let transform = animated::Transform {
        anchor: conv_pos_point(value.anchor_point.as_ref().unwrap_or(&POSITION_ZERO)),
        position,
        scale: conv_vec2(value.scale.as_ref().unwrap_or(&MULTIDIM_ONE_HUNDRED)),
        rotation: conv_scalar(rotation_in),
        skew: conv_scalar(value.skew.as_ref().unwrap_or(&FLOAT_VALUE_ZERO)),
        skew_angle: conv_scalar(value.skew_axis.as_ref().unwrap_or(&FLOAT_VALUE_ZERO)),
    };
    let opacity = conv_scalar(value.opacity.as_ref().unwrap_or(&FLOAT_VALUE_ONE_HUNDRED));
    (transform.into_model(), opacity)
}

pub fn conv_shape_transform(value: &schema::shapes::transform::TransformShape) -> GroupTransform {
    let rotation_in = match &value.transform.rotation {
        Some(any_trans) => match any_trans {
            schema::helpers::transform::AnyTransformR::Rotation(float_value) => float_value,
            // todo: need to actually handle split rotations
            schema::helpers::transform::AnyTransformR::SplitRotation { .. } => {
                todo!("split rotation")
            }
        },
        None => &FLOAT_VALUE_ZERO,
    };
    let position_in = match &value.transform.position {
        schema::helpers::transform::AnyTransformP::Position(position) => position,
        schema::helpers::transform::AnyTransformP::SplitPosition(_) => {
            // todo: split vectors
            todo!("split position");
        }
    };

    let transform = animated::Transform {
        anchor: conv_pos_point(
            value
                .transform
                .anchor_point
                .as_ref()
                .unwrap_or(&POSITION_ZERO),
        ),
        position: conv_pos_point(position_in),
        scale: conv_vec2(
            value
                .transform
                .scale
                .as_ref()
                .unwrap_or(&MULTIDIM_ONE_HUNDRED),
        ),
        rotation: conv_scalar(rotation_in),
        skew: conv_scalar(value.transform.skew.as_ref().unwrap_or(&FLOAT_VALUE_ZERO)),
        skew_angle: conv_scalar(
            value
                .transform
                .skew_axis
                .as_ref()
                .unwrap_or(&FLOAT_VALUE_ZERO),
        ),
    };

    let opacity = conv_scalar(
        value
            .transform
            .opacity
            .as_ref()
            .unwrap_or(&FLOAT_VALUE_ONE_HUNDRED),
    );

    GroupTransform {
        transform: transform.into_model(),
        opacity,
    }
}

pub fn conv_keyframes<'a, T: Tween>(
    keyframes: impl Iterator<Item = &'a schema::animated_properties::keyframe::Keyframe>,
    f: impl Fn(&schema::animated_properties::keyframe::Keyframe) -> T,
) -> Value<T> {
    let mut frames = vec![];
    let mut values = vec![];

    let collect_tangents = |handle: &Option<KeyframeBezierHandle>| {
        let mut handles = vec![];
        let Some(handle) = handle else { return handles };

        match (&handle.x_coordinate, &handle.y_coordinate) {
            (KeyframeComponent::ArrayOfValues(xarr), KeyframeComponent::ArrayOfValues(yarr)) => {
                handles.extend(
                    xarr.iter()
                        .take(2)
                        .zip(yarr.iter().take(2))
                        .map(|(x, y)| EasingHandle { x: *x, y: *y }),
                );
            }
            (KeyframeComponent::ArrayOfValues(xarr), KeyframeComponent::SingleValue(y)) => {
                handles.extend(xarr.iter().take(2).map(|x| EasingHandle { x: *x, y: *y }));
            }
            (KeyframeComponent::SingleValue(x), KeyframeComponent::ArrayOfValues(yarr)) => {
                handles.extend(yarr.iter().take(2).map(|y| EasingHandle { x: *x, y: *y }));
            }
            (KeyframeComponent::SingleValue(x), KeyframeComponent::SingleValue(y)) => {
                handles.push(EasingHandle { x: *x, y: *y });
            }
        }
        handles
    };

    for keyframe in keyframes {
        let hold = keyframe
            .base
            .hold
            .as_ref()
            .map(|b| b.eq(&BoolInt::True))
            .unwrap_or(false);
        let in_tangents = collect_tangents(&keyframe.base.in_tangent);
        let out_tangents = collect_tangents(&keyframe.base.out_tangent);
        let tangents: Vec<_> = in_tangents.into_iter().zip(out_tangents).collect();
        if tangents.is_empty() {
            frames.push(Time {
                frame: keyframe.base.time,
                in_tangent: None,
                out_tangent: None,
                hold,
            });
            values.push(f(keyframe));
        } else {
            for (in_tangent, out_tangent) in tangents {
                frames.push(Time {
                    frame: keyframe.base.time,
                    in_tangent: Some(in_tangent),
                    out_tangent: Some(out_tangent),
                    hold,
                });
                values.push(f(keyframe));
            }
        }
    }
    Value::Animated(runtime::model::Animated {
        times: frames,
        values,
    })
}

fn conv_keyframe_handle(handle: &KeyframeBezierHandle) -> EasingHandle {
    let KeyframeBezierHandle {
        x_coordinate,
        y_coordinate,
    } = handle;
    let x = match x_coordinate {
        KeyframeComponent::ArrayOfValues(arr) => {
            assert!(arr.len() == 1, "{arr:?}");
            arr[0]
        }
        KeyframeComponent::SingleValue(v) => *v,
    };
    let y = match y_coordinate {
        KeyframeComponent::ArrayOfValues(arr) => {
            assert!(arr.len() == 1);
            arr[0]
        }
        KeyframeComponent::SingleValue(v) => *v,
    };
    EasingHandle { x, y }
}

fn conv_gradient_colors(
    value: &schema::animated_properties::gradient_colors::GradientColors,
) -> runtime::model::ColorStops {
    use schema::animated_properties::animated_property::AnimatedPropertyK::*;

    let count = value.count;
    match &value.colors.animated_property.value {
        Static(value) => runtime::model::ColorStops::Fixed({
            let mut stops = runtime::model::fixed::ColorStops::new();
            let raw = conv_stops(value, count);
            for values in raw {
                stops.push(
                    (
                        values[0] as f32,
                        runtime::model::fixed::Color::new([
                            values[1] as f32,
                            values[2] as f32,
                            values[3] as f32,
                            values[4] as f32,
                        ]),
                    )
                        .into(),
                );
            }
            stops
        }),
        AnimatedValue(animated) => {
            let mut frames = vec![];
            let mut values: Vec<Vec<f64>> = vec![];
            for value in animated {
                let hold = value
                    .base
                    .hold
                    .as_ref()
                    .map(|b| b.eq(&BoolInt::True))
                    .unwrap_or(false);
                frames.push(Time {
                    frame: value.base.time,
                    in_tangent: value.base.in_tangent.as_ref().map(conv_keyframe_handle),
                    out_tangent: value.base.out_tangent.as_ref().map(conv_keyframe_handle),
                    hold,
                });

                let stops = conv_stops(&value.value, count)
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>();

                values.push(stops);
            }
            runtime::model::ColorStops::Animated(animated::ColorStops {
                frames,
                values,
                count,
            })
        }
    }
}

fn conv_stroke(
    value: &schema::shapes::base_stroke::BaseStrokeShape,
    default_join: Join,
    default_cap: Cap,
) -> model::Stroke {
    use schema::constants::{
        line_cap::LineCap, line_join::LineJoin, stroke_dash_type::StrokeDashType,
    };

    let stroke = animated::Stroke {
        width: conv_scalar(&value.width),
        join: match value.line_join {
            Some(LineJoin::Bevel) => Join::Bevel,
            Some(LineJoin::Round) => Join::Round,
            Some(LineJoin::Miter) => Join::Miter,
            None => default_join,
        },
        miter_limit: value.miter_limit,
        cap: match value.line_cap {
            Some(LineCap::Butt) => Cap::Butt,
            Some(LineCap::Round) => Cap::Round,
            Some(LineCap::Square) => Cap::Square,
            None => default_cap,
        },
    };
    let mut pattern = Vec::new();
    let mut offset = Value::Fixed(0.0);
    for dash in value.dashes.iter().flatten() {
        // Like lottie-web, every length that is not the offset is part of the pattern.
        match (&dash.dash_type, &dash.length) {
            (Some(StrokeDashType::Offset), Some(length)) => offset = conv_scalar(length),
            (_, Some(length)) => pattern.push(conv_scalar(length)),
            (_, None) => {}
        }
    }
    if pattern.is_empty() {
        stroke.into_model()
    } else {
        animated::DashedStroke {
            stroke,
            pattern,
            offset,
        }
        .into_model()
    }
}

fn conv_draw(value: &schema::shapes::AnyShape) -> Option<runtime::model::Draw> {
    use schema::shapes::AnyShape;

    match value {
        AnyShape::Fill(value) => {
            let color = conv_color(&value.color);
            let brush = animated::Brush::Solid(color).into_model();
            let opacity = conv_scalar(&value.shape_style.opacity);
            Some(runtime::model::Draw {
                stroke: None,
                brush,
                opacity,
            })
        }
        AnyShape::Stroke(value) => {
            let stroke = conv_stroke(&value.base_stroke, Join::Bevel, Cap::Butt);
            let color = conv_color(&value.stroke_color);
            let brush = animated::Brush::Solid(color).into_model();
            let opacity = conv_scalar(&value.shape_style.opacity);
            Some(runtime::model::Draw {
                stroke: Some(stroke),
                brush,
                opacity,
            })
        }
        AnyShape::GradientFill(value) => {
            let is_radial = matches!(value.gradient.gradient_type, Some(GradientType::Radial));
            let start_point = conv_multi_point(&value.gradient.start_point);
            let end_point = conv_multi_point(&value.gradient.end_point);
            let gradient = animated::Gradient {
                is_radial,
                start_point,
                end_point,
                stops: conv_gradient_colors(&value.gradient.colors),
            };
            let brush = animated::Brush::Gradient(gradient).into_model();
            Some(Draw {
                stroke: None,
                brush,
                opacity: Value::Fixed(100.0),
            })
        }
        AnyShape::GradientStroke(value) => {
            let stroke = conv_stroke(&value.base_stroke, Join::Round, Cap::Round);
            let is_radial = matches!(
                value
                    .gradient
                    .gradient_type
                    .as_ref()
                    .unwrap_or(&GradientType::Linear),
                GradientType::Radial
            );
            let start_point = conv_multi_point(&value.gradient.start_point);
            let end_point = conv_multi_point(&value.gradient.end_point);
            let gradient = animated::Gradient {
                is_radial,
                start_point,
                end_point,
                stops: conv_gradient_colors(&value.gradient.colors),
            };
            let brush = animated::Brush::Gradient(gradient).into_model();
            Some(Draw {
                stroke: Some(stroke),
                brush,
                opacity: Value::Fixed(100.0),
            })
        }
        _ => None,
    }
}

fn is_shape_hidden(value: &AnyShape) -> bool {
    let element = match value {
        AnyShape::Group(value) => &value.graphic_element,
        AnyShape::Rectangle(value) => &value.shape.graphic_element,
        AnyShape::Ellipse(value) => &value.shape.graphic_element,
        AnyShape::Path(value) => &value.shape.graphic_element,
        AnyShape::PolyStar(value) => &value.shape.graphic_element,
        AnyShape::Fill(value) => &value.shape_style.graphic_element,
        AnyShape::Stroke(value) => &value.shape_style.graphic_element,
        AnyShape::GradientFill(value) => &value.shape_style.graphic_element,
        AnyShape::GradientStroke(value) => &value.shape_style.graphic_element,
        AnyShape::Trim(value) => &value.modifier.graphic_element,
        AnyShape::Repeater(value) => &value.modifier.graphic_element,
        _ => return false,
    };
    element.hidden == Some(true)
}

fn conv_shape(value: &schema::shapes::AnyShape) -> Option<crate::runtime::model::Shape> {
    if is_shape_hidden(value) {
        return None;
    }

    match conv_draw(value) {
        Some(draw) => {
            return Some(crate::runtime::model::Shape::Draw(draw));
        }
        _ => {
            if let Some(geometry) = conv_geometry(value) {
                return Some(crate::runtime::model::Shape::Geometry(geometry));
            }
        }
    }

    match value {
        schema::shapes::AnyShape::Group(value) => {
            let mut shapes = vec![];
            let mut group_transform = None;
            for item in &value.shapes {
                match item {
                    schema::shapes::AnyShape::Transform(transform) => {
                        group_transform = Some(conv_shape_transform(transform));
                    }
                    _ => {
                        if let Some(shape) = conv_shape(item) {
                            shapes.push(shape);
                        }
                    }
                }
            }
            if !shapes.is_empty() {
                Some(crate::runtime::model::Shape::Group(shapes, group_transform))
            } else {
                None
            }
        }
        schema::shapes::AnyShape::Repeater(value) => {
            use schema::constants::composite::Composite;
            use schema::helpers::transform::{AnyTransformP, AnyTransformR};

            let transform = &value.transform.transform.transform;
            let position = match &transform.position {
                AnyTransformP::Position(position) => conv_pos_point(position),
                AnyTransformP::SplitPosition(SplitVector { x, y, .. }) => {
                    Position::SplitValues((conv_scalar(x), conv_scalar(y)))
                }
            };
            let rotation = transform
                .rotation
                .as_ref()
                .map(|rotation| match rotation {
                    AnyTransformR::Rotation(value) => value,
                    AnyTransformR::SplitRotation { z_rotation, .. } => z_rotation,
                })
                .unwrap_or(&FLOAT_VALUE_ZERO);
            let repeater = animated::Repeater {
                copies: conv_scalar(&value.copies),
                offset: conv_scalar(value.offset.as_ref().unwrap_or(&FLOAT_VALUE_ZERO)),
                anchor_point: conv_pos_point(
                    transform.anchor_point.as_ref().unwrap_or(&POSITION_ZERO),
                ),
                position,
                rotation: conv_scalar(rotation),
                scale: conv_vec2(transform.scale.as_ref().unwrap_or(&MULTIDIM_ONE_HUNDRED)),
                start_opacity: conv_scalar(
                    value
                        .transform
                        .start_opacity
                        .as_ref()
                        .unwrap_or(&FLOAT_VALUE_ONE_HUNDRED),
                ),
                end_opacity: conv_scalar(
                    value
                        .transform
                        .end_opacity
                        .as_ref()
                        .unwrap_or(&FLOAT_VALUE_ONE_HUNDRED),
                ),
                composite: match value.composite.as_ref().unwrap_or(&Composite::Below) {
                    Composite::Below => RepeaterComposite::Below,
                    Composite::Above => RepeaterComposite::Above,
                },
            };
            Some(crate::runtime::model::Shape::Repeater(
                repeater.into_model(),
            ))
        }
        schema::shapes::AnyShape::Trim(value) => {
            let trim = animated::Trim {
                mode: match value.multiple {
                    Some(
                        schema::constants::trim_multiple_shapes::TrimMultipleShapes::Sequential,
                    ) => model::TrimMode::Sequential,
                    _ => model::TrimMode::Parallel,
                },
                start: conv_scalar(&value.start),
                end: conv_scalar(&value.end),
                offset: conv_scalar(&value.offset),
            };
            Some(crate::runtime::model::Shape::Trim(trim.into_model()))
        }
        _ => None,
    }
}

fn conv_geometry(value: &schema::shapes::AnyShape) -> Option<crate::runtime::model::Geometry> {
    use schema::shapes::AnyShape;
    match value {
        AnyShape::Ellipse(value) => {
            let ellipse = animated::Ellipse {
                is_ccw: matches!(
                    value.shape.direction,
                    Some(schema::constants::shape_direction::ShapeDirection::Reversed)
                ),
                position: conv_pos_point(&value.position),
                size: conv_size(&value.size),
            };
            Some(crate::runtime::model::Geometry::Ellipse(ellipse))
        }
        AnyShape::Rectangle(value) => {
            let rect = animated::Rect {
                is_ccw: matches!(
                    value.shape.direction,
                    Some(schema::constants::shape_direction::ShapeDirection::Reversed)
                ),
                position: conv_pos_point(&value.position),
                size: conv_size(&value.size),
                corner_radius: conv_scalar(&value.rounded_corner_radius),
            };
            Some(crate::runtime::model::Geometry::Rect(rect))
        }
        AnyShape::Path(value) => conv_shape_geometry(&value.shape_property),
        AnyShape::PolyStar(value) => conv_polystar_geometry(value),
        _ => None,
    }
}

fn conv_polystar_geometry(
    value: &schema::shapes::polystar::PolyStarShape,
) -> Option<runtime::model::Geometry> {
    use schema::constants::star_type::StarType;

    let is_polygon = matches!(value.star_type, StarType::Polygon);
    let position = conv_pos_point(&value.position);
    let outer_radius = conv_scalar(&value.outer_radius);
    let outer_roundness = conv_scalar(&value.outer_roundness);
    let rotation = conv_scalar(&value.rotation);
    let points = conv_scalar(&value.points);

    let (inner_radius, inner_roundness) = if is_polygon {
        (Value::Fixed(0.0), Value::Fixed(0.0))
    } else {
        let ir = value
            .inner_radius
            .as_ref()
            .map(conv_scalar)
            .unwrap_or(Value::Fixed(0.0));
        let is = value
            .inner_roundness
            .as_ref()
            .map(conv_scalar)
            .unwrap_or(Value::Fixed(0.0));
        (ir, is)
    };

    let star = animated::Star {
        is_polygon,
        direction: 1.0,
        position,
        inner_radius,
        inner_roundness,
        outer_radius,
        outer_roundness,
        rotation,
        points,
    };
    Some(star.into_model())
}

pub fn conv_shape_geometry(
    value: &schema::animated_properties::shape_property::ShapeProperty,
) -> Option<runtime::model::Geometry> {
    use schema::animated_properties::shape_property::ShapePropertyK::*;
    let mut is_closed = false;
    match &value.value {
        Static(value) => {
            let (points, is_closed) = conv_spline(value);
            let mut path = vec![];
            points.as_slice().to_path(is_closed, &mut path);
            Some(runtime::model::Geometry::Fixed(path))
        }
        Animated(animated) => {
            // Build frames & values for the animated spline
            let mut frames = vec![];
            let mut values = vec![];

            for (idx, value) in animated.iter().enumerate() {
                // Extract hold from base key properties
                let hold = value
                    .base
                    .hold
                    .as_ref()
                    .map(|b| b.eq(&BoolInt::True))
                    .unwrap_or(false);
                // Add frame time and easing
                frames.push(Time {
                    frame: value.base.time,
                    in_tangent: value.base.in_tangent.as_ref().map(conv_keyframe_handle),
                    out_tangent: value.base.out_tangent.as_ref().map(conv_keyframe_handle),
                    hold,
                });
                // Get converted spline points for keyframe bezier at the start
                let start_bezier = {
                    if let Some(start) = &value.start {
                        start.first()?.clone()
                    } else {
                        // No keyframe was present - we look for the previous end/start
                        let prev = animated.get(idx - 1)?;
                        // Take the previous end if present, otherwise the previous start.
                        if let Some(prev_end) = prev.end.as_ref() {
                            if let Some(prev_end_bezier) = prev_end.first() {
                                prev_end_bezier.clone()
                            } else {
                                prev.start.as_ref()?.first()?.clone()
                            }
                        } else {
                            prev.start.as_ref()?.first()?.clone()
                        }
                    }
                };
                let (points, is_frame_closed) = conv_spline(&start_bezier);
                // Get converted spline points for keyframe bezier at the end
                let end_points = value.end.as_ref().and_then(|end_beziers| {
                    let end_bezier = end_beziers.first()?;
                    let (end_points, is_end_frame_closed) = conv_spline(end_bezier);
                    is_closed |= is_end_frame_closed;
                    Some(end_points)
                });
                // Add the keyframe values
                values.push(animated::SplineKeyframeValues {
                    start: points,
                    end: end_points,
                });
                is_closed |= is_frame_closed;
            }
            Some(runtime::model::Geometry::Spline(animated::Spline {
                is_closed,
                times: frames,
                values,
            }))
        }
    }
}

pub fn conv_spline(value: &schema::helpers::bezier::Bezier) -> (Vec<Point>, bool) {
    use core::iter::repeat;
    let mut points = Vec::with_capacity(value.vertices.len() * 3);
    let is_closed = value.closed.unwrap_or(false);

    for ((v, i), o) in value
        .vertices
        .iter()
        .zip(value.in_tangents.iter().chain(repeat(&[0.0, 0.0])))
        .zip(value.out_tangents.iter().chain(repeat(&[0.0, 0.0])))
    {
        points.push((v[0], v[1]).into());
        points.push((i[0], i[1]).into());
        points.push((o[0], o[1]).into());
    }
    (points, is_closed)
}

pub fn conv_blend_mode(
    value: &crate::schema::constants::blend_mode::BlendMode,
) -> Option<BlendMode> {
    use crate::schema::constants::blend_mode::BlendMode::*;

    Some(match value {
        Normal => return None,
        Multiply => BlendMode::from(Mix::Multiply),
        Screen => BlendMode::from(Mix::Screen),
        Overlay => BlendMode::from(Mix::Overlay),
        Darken => BlendMode::from(Mix::Darken),
        Lighten => BlendMode::from(Mix::Lighten),
        ColorDodge => BlendMode::from(Mix::ColorDodge),
        ColorBurn => BlendMode::from(Mix::ColorBurn),
        HardLight => BlendMode::from(Mix::HardLight),
        SoftLight => BlendMode::from(Mix::SoftLight),
        Difference => BlendMode::from(Mix::Difference),
        Exclusion => BlendMode::from(Mix::Exclusion),
        Hue => BlendMode::from(Mix::Hue),
        Saturation => BlendMode::from(Mix::Saturation),
        Color => BlendMode::from(Mix::Color),
        Luminosity => BlendMode::from(Mix::Luminosity),
        Add => unimplemented!(),
        HardMix => unimplemented!(),
    })
}

pub fn conv_scalar(float_value: &schema::animated_properties::value::FloatValue) -> Value<f64> {
    use crate::schema::animated_properties::animated_property::AnimatedPropertyK::*;
    match &float_value.animated_property.value {
        Static(number) => Value::Fixed(*number),
        AnimatedValue(keyframes) => {
            let mut frames = vec![];
            let mut values = vec![];
            for keyframe in keyframes {
                let start_time = keyframe.base.time;
                let data = keyframe.value[0];
                let hold = keyframe
                    .base
                    .hold
                    .as_ref()
                    .map(|b| b.eq(&BoolInt::True))
                    .unwrap_or(false);
                frames.push(crate::runtime::model::Time {
                    frame: start_time,
                    in_tangent: keyframe.base.in_tangent.as_ref().map(conv_keyframe_handle),
                    out_tangent: keyframe.base.out_tangent.as_ref().map(conv_keyframe_handle),
                    hold,
                });
                values.push(data);
                // todo: end_value deprecated but should we still push it if it
                // exists?
            }
            Value::Animated(model::Animated {
                times: frames,
                values,
            })
        }
    }
}

pub fn conv_multi<T: Tween>(
    multidimensional: &schema::animated_properties::multi_dimensional::MultiDimensional,
    f: impl Fn(&Vec<f64>) -> T,
) -> Value<T> {
    use crate::schema::animated_properties::animated_property::AnimatedPropertyK::*;

    match &multidimensional.animated_property.value {
        Static(components) => Value::Fixed(f(components)),
        AnimatedValue(keyframes) => conv_keyframes(keyframes.iter(), |k| f(&k.value)),
    }
}

pub fn conv_multi_color<T: Tween>(
    color: &schema::animated_properties::color_value::ColorValue,
    f: impl Fn(&Vec<f64>) -> T,
) -> Value<T> {
    use crate::schema::animated_properties::animated_property::AnimatedPropertyK::*;

    match &color.animated_property.value {
        Static(components) => Value::Fixed(f(components)),
        AnimatedValue(keyframes) => conv_keyframes(keyframes.iter(), |k| f(&k.value)),
    }
}

pub fn conv_pos_point(value: &schema::animated_properties::position::Position) -> Position {
    use crate::schema::animated_properties::position::PositionValueK::*;

    fn point(value: &[f64]) -> Point {
        match value.get(..2) {
            Some([x, y]) => Point::new(*x, *y),
            _ => Point::ORIGIN,
        }
    }

    fn temporal_handle(handle: &KeyframeBezierHandle) -> Option<EasingHandle> {
        // use the first easing component for distance along the spatial path
        fn first(component: &KeyframeComponent) -> Option<f64> {
            match component {
                KeyframeComponent::SingleValue(value) => Some(*value),
                KeyframeComponent::ArrayOfValues(values) => values.first().copied(),
            }
        }
        Some(EasingHandle {
            x: first(&handle.x_coordinate)?,
            y: first(&handle.y_coordinate)?,
        })
    }

    match &value.value {
        Static(components) => Position::Value(Value::Fixed(point(components))),
        Animated(keyframes)
            if keyframes.iter().any(|keyframe| {
                keyframe.value_in_tangent.is_some() || keyframe.value_out_tangent.is_some()
            }) =>
        {
            let spatial_keyframes = keyframes
                .iter()
                .map(|keyframe| {
                    let base = &keyframe.keyframe.base;
                    SpatialKeyframe {
                        time: Time {
                            frame: base.time,
                            in_tangent: base.in_tangent.as_ref().and_then(temporal_handle),
                            out_tangent: base.out_tangent.as_ref().and_then(temporal_handle),
                            hold: base.hold == Some(BoolInt::True),
                        },
                        value: point(&keyframe.keyframe.value),
                        out_tangent: keyframe
                            .value_out_tangent
                            .as_ref()
                            .map(|v| point(v).to_vec2()),
                        in_tangent: keyframe
                            .value_in_tangent
                            .as_ref()
                            .map(|v| point(v).to_vec2()),
                    }
                })
                .collect();
            Position::Spatial(SpatialPosition::new(spatial_keyframes))
        }
        Animated(keyframes) => Position::Value(conv_keyframes(
            keyframes.iter().map(|keyframe| &keyframe.keyframe),
            |keyframe| point(&keyframe.value),
        )),
    }
}

pub fn conv_multi_point(
    value: &schema::animated_properties::multi_dimensional::MultiDimensional,
) -> Value<Point> {
    conv_multi(value, |x| {
        let (x0, x1) = match x.get(0..=1) {
            Some([x0, x1]) => (*x0, *x1),
            _ => (0.0, 0.0),
        };
        Point::new(x0, x1)
    })
}

pub fn conv_color(value: &schema::animated_properties::color_value::ColorValue) -> Value<Color> {
    conv_multi_color(value, |x| {
        let (x0, x1, x2) = match x.get(0..=2) {
            Some([x0, x1, x2]) => (*x0, *x1, *x2),
            _ => (0.0, 0.0, 0.0),
        };
        Color::new([x0 as f32, x1 as f32, x2 as f32, 1.0])
    })
}

pub fn conv_vec2(value: &MultiDimensional) -> Value<Vec2> {
    conv_multi(value, |x| {
        let (x0, x1) = match x.get(0..=1) {
            Some([x0, x1]) => (*x0, *x1),
            _ => (0.0, 0.0),
        };
        Vec2::new(x0, x1)
    })
}

pub fn conv_size(value: &MultiDimensional) -> Value<Size> {
    conv_multi(value, |x| {
        let (x0, x1) = match x.get(0..=1) {
            Some([x0, x1]) => (*x0, *x1),
            _ => (0.0, 0.0),
        };
        Size::new(x0, x1)
    })
}

pub fn conv_stops(value: &[f64], count: usize) -> Vec<[f64; 5]> {
    let mut stops: Vec<[f64; 5]> = Vec::new();
    let mut alpha_stops: Vec<(f64, f64)> = Vec::new();
    for chunk in value.chunks_exact(4) {
        stops.push([chunk[0], chunk[1], chunk[2], chunk[3], 1.0]);
        if stops.len() >= count {
            // there is alpha data at the end of the list, which is a sequence
            // of (offset, alpha) pairs
            for chunk in value.chunks_exact(2).skip(count * 2) {
                let offset = chunk[0];
                let alpha = chunk[1];
                alpha_stops.push((offset, alpha));
            }

            for stop in stops.iter_mut() {
                let mut last: Option<(f64, f64)> = None;
                for &(b, alpha_b) in alpha_stops.iter() {
                    if let Some((a, alpha_a)) = last.take() {
                        let x = stop[0];
                        let t = normalize_to_range(a, b, x);

                        let alpha_interp = alpha_a.tween(&alpha_b, t, &Easing::LERP);
                        let alpha_interp = if (x >= a && x <= b) && (t <= 0.25) && (x <= 0.1) {
                            alpha_a
                        } else {
                            alpha_interp
                        }; // todo: this is a hack to get alpha rendering with a
                        // falloff similar to LottieFiles

                        let alpha_interp = if (x >= a && x <= b) && (t >= 0.75) && (x >= 0.9) {
                            alpha_b
                        } else {
                            alpha_interp
                        }; // todo: this is a hack to get alpha rendering with a
                        // falloff similar to LottieFiles

                        stop[4] = stop[4].min(alpha_interp);
                    }
                    last = Some((b, alpha_b));
                }
            }
            break;
        }
    }

    stops
}

pub fn normalize_to_range(a: f64, b: f64, x: f64) -> f64 {
    if a == b {
        // Avoid division by zero if a and b are the same
        return 0.0;
    }

    // Calculate the normalized value
    (x - a) / (b - a)
}

#[cfg(test)]
mod tests {
    use crate::{
        import::converters::{conv_layer, conv_shape},
        model::{self, Content, RepeaterComposite},
        schema::{
            animated_properties::{
                animated_property::{AnimatedProperty, AnimatedPropertyK},
                position::{Position, PositionValueK},
                value::FloatValue,
            },
            helpers::{
                int_boolean::BoolInt,
                transform::{AnyTransformP, AnyTransformR, Transform},
                visual_object::VisualObject,
            },
            layers::{AnyLayer, layer::Layer, shape::ShapeLayer, visual::VisualLayer},
            shapes::AnyShape,
        },
    };
    use kurbo::{Point, Vec2};
    use serde_json::json;

    #[expect(deprecated, reason = "Uses deprecated VisualLayer fields")]
    fn make_shape_layer(hidden: bool, matte_target: bool) -> AnyLayer {
        AnyLayer::Shape(ShapeLayer {
            visual_layer: VisualLayer {
                layer: Layer {
                    visual_object: VisualObject {
                        name: Some("test".to_string()),
                        match_name: None,
                    },
                    layer_type: 4,
                    three_dimensional: None,
                    index: Some(0),
                    start_time: Some(0.0),
                    in_point: 0.0,
                    out_point: 60.0,
                    hidden: if hidden { Some(true) } else { None },
                    parent_index: None,
                    time_stretch: None,
                },
                transform: Transform {
                    anchor_point: None,
                    position: AnyTransformP::Position(Position {
                        property_index: None,
                        animated: Some(BoolInt::False),
                        expression: None,
                        length: None,
                        value: PositionValueK::Static(vec![0.0, 0.0]),
                    }),
                    scale: None,
                    rotation: Some(AnyTransformR::Rotation(FloatValue {
                        animated_property: AnimatedProperty {
                            animated: Some(BoolInt::False),
                            property_index: None,
                            expression: None,
                            slot_id: None,
                            value: AnimatedPropertyK::Static(0.0),
                        },
                    })),
                    opacity: None,
                    skew: None,
                    skew_axis: None,
                },
                matte_mode: None,
                matte_target: if matte_target {
                    Some(BoolInt::True)
                } else {
                    None
                },
                masks_properties: None,
                effects: None,
                rotate_to_match_anim_pos_path: None,
                matte_layer_index: None,
                has_mask: None,
                motion_blur: None,
                blend_mode: None,
                css_class: None,
                id: None,
                tag_name: None,
                tranform_before_mask_deprecated: None,
                transform_before_mask: None,
            },
            shapes: vec![],
        })
    }

    #[test]
    fn hidden_layer_retains_content() {
        let source = make_shape_layer(true, false);
        let (layer, ..) = conv_layer(&source).unwrap();
        assert!(layer.hidden);
        assert!(matches!(layer.content, Content::Shape(_)));
    }

    #[test]
    fn hidden_matte_layer_retains_is_matte_source() {
        let source = make_shape_layer(true, true);
        let (layer, ..) = conv_layer(&source).unwrap();
        assert!(layer.hidden);
        assert!(layer.is_matte_source);
    }

    #[test]
    fn visible_matte_layer_has_is_matte_source_true() {
        let source = make_shape_layer(false, true);
        let (layer, ..) = conv_layer(&source).unwrap();
        assert!(layer.is_matte_source);
    }

    #[test]
    fn visible_layer_has_content() {
        let source = make_shape_layer(false, false);
        let (layer, ..) = conv_layer(&source).unwrap();
        assert!(matches!(layer.content, Content::Shape(_)));
    }

    #[test]
    fn image_assets_and_layer_references_are_retained() {
        let composition = crate::Composition::from_json(serde_json::json!({
            "v": "5.5.2",
            "fr": 60,
            "ip": 0,
            "op": 60,
            "w": 512,
            "h": 512,
            "assets": [{
                "id": "texture",
                "h": 32,
                "w": 64,
                "u": "i/",
                "p": "texture.png",
                "e": 0
            }],
            "layers": [{
                "ty": 2,
                "ind": 1,
                "ip": 0,
                "op": 60,
                "st": 0,
                "refId": "texture",
                "ks": {
                    "a": { "a": 0, "k": [0, 0] },
                    "p": { "a": 0, "k": [0, 0] },
                    "s": { "a": 0, "k": [100, 100] },
                    "r": { "a": 0, "k": 0 },
                    "o": { "a": 0, "k": 100 },
                    "sk": { "a": 0, "k": 0 },
                    "sa": { "a": 0, "k": 0 }
                }
            }]
        }))
        .unwrap();

        let image = composition.images.get("texture").unwrap();
        assert_eq!(image.width, Some(64.0));
        assert_eq!(image.height, Some(32.0));
        assert_eq!(image.location(), "i/texture.png");
        assert!(!image.embedded);
        assert!(matches!(
            &composition.layers[0].content,
            Content::Image { asset_id } if asset_id == "texture"
        ));
    }

    #[test]
    fn solid_stroke_retains_dash_pattern_and_offset() {
        let source = serde_json::from_value(serde_json::json!({
            "ty": "st", "w": { "a": 0, "k": 3 }, "o": { "a": 0, "k": 100 },
            "c": { "a": 0, "k": [1, 0, 0, 1] },
            "d": [
                { "n": "d", "v": { "a": 0, "k": 8 } },
                { "n": "o", "v": { "a": 0, "k": -2 } },
                { "n": "g", "v": { "a": 0, "k": 5 } }
            ]
        }))
        .unwrap();
        let stroke = super::conv_draw(&source).unwrap().stroke.unwrap();
        assert!(
            stroke.is_fixed(),
            "a static dash pattern should be evaluated once"
        );
        let stroke = stroke.evaluate(0.0);
        assert_eq!(stroke.as_ref().dash_pattern.as_slice(), &[8.0, 5.0]);
        assert_eq!(stroke.as_ref().dash_offset, -2.0);
    }

    #[test]
    fn dash_without_type_is_part_of_the_pattern() {
        let source = serde_json::from_value(serde_json::json!({
            "ty": "st", "w": { "a": 0, "k": 3 }, "o": { "a": 0, "k": 100 },
            "c": { "a": 0, "k": [1, 0, 0, 1] },
            "d": [
                { "v": { "a": 0, "k": 8 } },
                { "n": "g", "v": { "a": 0, "k": 5 } }
            ]
        }))
        .unwrap();
        let stroke = super::conv_draw(&source).unwrap().stroke.unwrap();
        let stroke = stroke.evaluate(0.0);
        assert_eq!(stroke.as_ref().dash_pattern.as_slice(), &[8.0, 5.0]);
    }

    #[test]
    fn gradient_stroke_evaluates_dash_keyframes_at_fixed_width() {
        let source = serde_json::json!({
            "ty": "gs", "w": { "a": 0, "k": 3 }, "o": { "a": 0, "k": 100 },
            "s": { "a": 0, "k": [0, 0] }, "e": { "a": 0, "k": [10, 0] },
            "g": { "p": 2, "k": { "a": 0, "k": [0, 1, 0, 0, 1, 0, 0, 1] } },
            "d": [
                { "n": "d", "v": { "a": 0, "k": 2 } },
                { "n": "g", "v": { "a": 0, "k": 5 } },
                { "n": "o", "v": { "a": 0, "k": 3 } }
            ]
        });
        // Each component alone must keep an otherwise fixed stroke animated.
        for component in 0..3 {
            let mut source = source.clone();
            source["d"][component]["v"] = serde_json::json!({ "a": 1, "k": [
                { "t": 0, "s": [1] }, { "t": 10, "s": [4] }
            ] });
            let source = serde_json::from_value(source).unwrap();
            let stroke = super::conv_draw(&source).unwrap().stroke.unwrap();
            for (frame, value) in [(0.0, 1.0), (10.0, 4.0)] {
                let mut expected = [2.0, 5.0, 3.0];
                expected[component] = value;
                let style = stroke.evaluate(frame);
                assert_eq!(style.as_ref().dash_pattern.as_slice(), &expected[..2]);
                assert_eq!(style.as_ref().dash_offset, expected[2]);
            }
        }
    }

    #[test]
    fn hidden_shape_items_are_skipped() {
        let source: AnyShape = serde_json::from_value(json!({
            "ty": "gr",
            "it": [
                { "ty": "rc", "hd": true, "d": 1,
                  "p": { "a": 0, "k": [0, 0] }, "s": { "a": 0, "k": [10, 10] }, "r": { "a": 0, "k": 0 } },
                { "ty": "el", "d": 1, "p": { "a": 0, "k": [0, 0] }, "s": { "a": 0, "k": [10, 10] } },
                { "ty": "tm", "hd": true, "m": 1,
                  "s": { "a": 0, "k": 0 }, "e": { "a": 0, "k": 50 }, "o": { "a": 0, "k": 0 } },
                { "ty": "fl", "hd": true, "c": { "a": 0, "k": [1, 0, 0, 1] }, "o": { "a": 0, "k": 100 } },
                { "ty": "fl", "c": { "a": 0, "k": [0, 0, 1, 1] }, "o": { "a": 0, "k": 100 } },
                { "ty": "tr", "p": { "a": 0, "k": [0, 0] }, "a": { "a": 0, "k": [0, 0] },
                  "s": { "a": 0, "k": [100, 100] }, "r": { "a": 0, "k": 0 }, "o": { "a": 0, "k": 100 } }
            ]
        }))
        .unwrap();

        let model::Shape::Group(shapes, _) = conv_shape(&source).unwrap() else {
            panic!("expected a group");
        };
        assert_eq!(shapes.len(), 2);
        assert!(matches!(shapes[0], model::Shape::Geometry(_)));
        assert!(matches!(shapes[1], model::Shape::Draw(_)));
    }

    #[test]
    fn hidden_group_is_skipped_with_its_content() {
        let group = |hidden: bool| -> AnyShape {
            serde_json::from_value(json!({
                "ty": "gr", "hd": hidden, "it": [
                    { "ty": "el", "d": 1, "p": { "a": 0, "k": [0, 0] }, "s": { "a": 0, "k": [10, 10] } }
                ]
            }))
            .unwrap()
        };
        assert!(conv_shape(&group(false)).is_some());
        assert!(conv_shape(&group(true)).is_none());
    }

    #[test]
    fn repeater_retains_split_position_identity_scale_and_composite() {
        let source: crate::schema::shapes::AnyShape = serde_json::from_value(serde_json::json!({
            "ty": "rp",
            "c": { "a": 0, "k": 3 },
            "m": 2,
            "tr": {
                "p": {
                    "s": true,
                    "x": { "a": 0, "k": 12 },
                    "y": { "a": 0, "k": 34 }
                }
            }
        }))
        .unwrap();

        let model::Shape::Repeater(model::Repeater::Fixed(repeater)) = conv_shape(&source).unwrap()
        else {
            panic!("expected a fixed repeater");
        };
        assert_eq!(repeater.position, Point::new(12.0, 34.0));
        assert_eq!(repeater.scale, Vec2::new(100.0, 100.0));
        assert_eq!(repeater.composite, RepeaterComposite::Above);
    }
}
