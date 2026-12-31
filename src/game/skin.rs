//! The skin a client sends at login, turned into the form of the player list. Character
//! creator ("persona") skins need their pieces, colours and animations too.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bedrock::auth::ClientData;
use bedrock::protocol::v662::enums::{AnimatedTextureType, AnimationExpression};
use bedrock::protocol::v662::types::{
    PersonaPiecesEntry, PieceTintColorsEntry, SerializedSkin, SerializedSkinAnimationFrame,
};
use uuid::Uuid;

use crate::Protocol;

fn decode(text: &str) -> Vec<u8> {
    STANDARD.decode(text.trim()).unwrap_or_default()
}

fn decode_text(text: &str) -> String {
    String::from_utf8(decode(text)).unwrap_or_default()
}

pub fn skin_from_client_data(data: &ClientData) -> SerializedSkin<Protocol> {
    let animations = data
        .animated_image_data
        .iter()
        .map(|a| SerializedSkinAnimationFrame {
            image_width: a.image_width.max(0) as u32,
            image_height: a.image_height.max(0) as u32,
            image_bytes: decode(&a.image),
            animation_type: match a.animation_type {
                1 => AnimatedTextureType::Face,
                2 => AnimatedTextureType::Body32x32,
                3 => AnimatedTextureType::Body128x128,
                _ => AnimatedTextureType::None,
            },
            frame_count: a.frames as f32,
            animation_expression: if a.animation_expression == 1 {
                AnimationExpression::Blinking
            } else {
                AnimationExpression::Linear
            },
        })
        .collect();
    let engine_version = decode_text(&data.skin_geometry_version);
    SerializedSkin {
        skin_id: data.skin_id.clone(),
        play_fab_id: data.play_fab_id.clone(),
        skin_resource_patch: decode_text(&data.skin_resource_patch),
        skin_image_width: data.skin_image_width.max(0) as u32,
        skin_image_height: data.skin_image_height.max(0) as u32,
        skin_image_bytes: decode(&data.skin_data),
        animations,
        cape_image_width: data.cape_image_width.max(0) as u32,
        cape_image_height: data.cape_image_height.max(0) as u32,
        cape_image_bytes: decode(&data.cape_data),
        geometry_data: decode_text(&data.skin_geometry),
        geometry_data_engine_version: engine_version,
        animation_data: decode_text(&data.skin_animation_data),
        cape_id: data.cape_id.clone(),
        full_id: Uuid::new_v4().to_string(),
        arm_size: data.arm_size.clone(),
        skin_color: data.skin_colour.clone(),
        persona_pieces: data
            .persona_pieces
            .iter()
            .map(|p| PersonaPiecesEntry {
                piece_id: p.piece_id.clone(),
                piece_type: p.piece_type.clone(),
                pack_id: p.pack_id.clone(),
                is_default_piece: p.default,
                product_id: p.product_id.clone(),
            })
            .collect(),
        piece_tint_colors: data
            .piece_tint_colours
            .iter()
            .map(|t| PieceTintColorsEntry {
                piece_type: t.piece_type.clone(),
                piece_tint_colors: t.colours.iter().cloned().collect(),
            })
            .collect(),
        is_premium_skin: data.premium_skin,
        is_persona_skin: data.persona_skin,
        is_persona_cape_on_classic_skin: data.cape_on_classic_skin,
        is_primary_user: true,
        overrides_player_appearance: data.override_skin,
    }
}
