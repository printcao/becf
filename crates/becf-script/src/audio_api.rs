//! 音频组件脚本层（BECF / Lua / Python 共用，2026-12-13）。
//!
//! ## 分工（硬边界）
//!
//! * **脚本层（本文件）**：Unity 字段名归一、参数校验、`0/-1` 返回值翻成可捕获错误、
//!   Lua/Python 对象方法到扁平宿主名的分派。**不解码、不混音、不碰设备**。
//! * **引擎侧**：`AudioSource`（`ComponentKind::Audio`）真进 `EntityWorld`、按
//!   `AudioComp` 播放、`audio::AudioEngine`（opus-pure + cpal）出声、`AudioListener.volume`。
//!
//! ## 引擎侧签名（必须实现一次，三语言共用）
//!
//! ```text
//! audio_play(entity)                          -> 1/0   按该实体 AudioSource.clip 播放
//! audio_stop(entity)                          -> 1/0
//! audio_pause(entity)                         -> 1/0
//! audio_resume(entity)                        -> 1/0
//! audio_play_one_shot(entity, clip[, volume]) -> 1/0   不占用 AudioSource 的播放槽
//! audio_listener_volume()                     -> 0.0..1.0
//! set_audio_listener_volume(v)                -> 1/0
//! audio_state(entity)                         -> {playing, t, clip, voice} | nil  （统计/断言）
//! audio_stats()                               -> {plays, stops, voices, dropped}    （统计/断言）
//! ```
//!
//! 约定：`0` = 失败（缺 clip / 无输出设备 / 实体不存在），引擎必须把原因写进
//! `[audio]` 日志；脚本层据此抛错，绝不静默成功。
//!
//! ## 字段名归一
//!
//! 用户口径用 Unity 名（`clip/volume/pitch/loop/mute/play_on_awake/spatial_blend/
//! min_distance/max_distance`），引擎 schema 历史名是 `looping/min_dist/max_dist`。
//! [`normalize_field`] 负责把 Unity 名映射到 schema 名，脚本按 Unity 名写即可；
//! 两边都没的字段原样透传，由引擎按“字段不存在”拒绝。

use crate::vm::{Host, Value};

/// Unity 组件名 → 引擎 `ComponentKind` 名（`ComponentKind::parse` 认的那些）。
pub const KIND_ALIASES: &[(&str, &str)] = &[
    ("audiosource", "Audio"),
    ("audio_source", "Audio"),
    ("audiolistener", "Audio"),
    ("boxcollider", "Collider"),
    ("spherecollider", "Collider"),
    ("capsulecollider", "Collider"),
    ("meshrenderer", "Mesh"),
    ("skinnedmeshrenderer", "Mesh"),
    ("meshfilter", "Mesh"),
    // 2D 精灵（契约 4.4 与第 1/2 节）：Unity 的 SpriteRenderer 是 2D 精灵，
    // 归一到 Sprite，绝不能落到 Mesh；SpriteAnimation/SpriteAnim 同理。
    // meshrenderer / skinnedmeshrenderer 仍归 Mesh（见引擎 component.rs 解析）。
    ("spriterenderer", "Sprite"),
    ("sprite", "Sprite"),
    ("spriteanimation", "SpriteAnimation"),
    ("spriteanim", "SpriteAnimation"),
    ("transform", "Transform"),
];

/// Unity 字段名 → 引擎 schema 字段名（只影响 Audio 类，其余字段原样透传）。
pub const FIELD_ALIASES: &[(&str, &str)] = &[
    ("loop", "looping"),
    ("looping", "looping"),
    ("min_distance", "min_dist"),
    ("max_distance", "max_dist"),
    ("spatial_blend", "spatial_blend"),
    ("play_on_awake", "play_on_awake"),
    ("output", "output"),
];

/// Unity `AudioSource` 的完整字段清单（文档/校验/演示共用）。
pub const AUDIO_SOURCE_FIELDS: &[&str] = &[
    "clip",
    "volume",
    "pitch",
    "loop",
    "mute",
    "play_on_awake",
    "spatial_blend",
    "min_distance",
    "max_distance",
];

/// 音频播放控制宿主名（引擎实现）。
pub const AUDIO_HOST_FNS: &[&str] = &[
    "audio_play",
    "audio_stop",
    "audio_pause",
    "audio_resume",
    "audio_play_one_shot",
    "audio_listener_volume",
    "set_audio_listener_volume",
    "audio_state",
    "audio_stats",
];

/// 组件名归一：`AudioSource` → `Audio`；未知名字原样返回（交给引擎报错）。
pub fn normalize_kind(kind: &str) -> String {
    let t = kind.trim();
    KIND_ALIASES
        .iter()
        .find(|(from, _)| t.eq_ignore_ascii_case(from))
        .map(|(_, to)| (*to).to_string())
        .unwrap_or_else(|| t.to_string())
}

/// 字段名归一（Audio 专用别名表）。
pub fn normalize_field(field: &str) -> String {
    let t = field.trim();
    FIELD_ALIASES
        .iter()
        .find(|(from, _)| t.eq_ignore_ascii_case(from))
        .map(|(_, to)| (*to).to_string())
        .unwrap_or_else(|| t.to_string())
}

fn fail(what: &str, entity: i64) -> String {
    format!(
        "{what}(entity={entity}) 失败：AudioSource 缺 clip、实体不存在，或输出设备不可用\
         （引擎 `[audio]` 日志给出具体原因）"
    )
}

/// 播放控制分派：Lua `e:play()` / Python `e.play()` 与 BECF `audio_play(e)` 同语义。
pub fn dispatch_audio(
    host: &mut dyn Host,
    name: &str,
    entity: i64,
    args: &[Value],
) -> Result<Value, String> {
    let e = Value::Num(entity as f64);
    match name {
        "play" | "audio_play" => {
            if host.call("audio_play", &[e]).num() != 0.0 {
                Ok(Value::Num(1.0))
            } else {
                Err(fail("audio_play", entity))
            }
        }
        "stop" | "audio_stop" => {
            if host.call("audio_stop", &[e]).num() != 0.0 {
                Ok(Value::Num(1.0))
            } else {
                Err(format!("audio_stop(entity={entity}) 失败：该实体没有在播的 AudioSource"))
            }
        }
        "pause" | "audio_pause" => {
            if host.call("audio_pause", &[e]).num() != 0.0 {
                Ok(Value::Num(1.0))
            } else {
                Err(format!("audio_pause(entity={entity}) 失败：该实体没有在播的 AudioSource"))
            }
        }
        "resume" | "audio_resume" => {
            if host.call("audio_resume", &[e]).num() != 0.0 {
                Ok(Value::Num(1.0))
            } else {
                Err(format!("audio_resume(entity={entity}) 失败：该实体没有暂停中的 AudioSource"))
            }
        }
        "play_one_shot" | "audio_play_one_shot" => {
            let clip = args.first().map(Value::as_str).unwrap_or_default();
            if clip.trim().is_empty() {
                return Err("play_one_shot 需要 clip 资源名（项目相对路径或名字）".into());
            }
            let volume = args.get(1).map(|v| v.num()).unwrap_or(1.0);
            let ret = host.call(
                "audio_play_one_shot",
                &[e, Value::Str(clip.clone()), Value::Num(volume)],
            );
            if ret.num() != 0.0 {
                Ok(Value::Num(1.0))
            } else {
                Err(format!(
                    "audio_play_one_shot(clip={clip}) 失败：资源不存在或输出设备不可用"
                ))
            }
        }
        "state" | "audio_state" => Ok(host.call("audio_state", &[e])),
        other => Err(format!("未知音频方法 `{other}`")),
    }
}

/// `AudioListener.volume` 读。
pub fn listener_volume(host: &mut dyn Host) -> f64 {
    let v = host.call("audio_listener_volume", &[]).num();
    if v.is_finite() {
        v
    } else {
        1.0
    }
}

/// `AudioListener.volume` 写（0.0..1.0，越界钳制）。
pub fn set_listener_volume(host: &mut dyn Host, v: f64) {
    let clamped = v.clamp(0.0, 1.0);
    let _ = host.call("set_audio_listener_volume", &[Value::Num(clamped)]);
}

/// 运行统计（`{plays, stops, voices, dropped}`），供无头验收断言。
pub fn stats(host: &mut dyn Host) -> Value {
    host.call("audio_stats", &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Rec {
        calls: Vec<(String, Vec<Value>)>,
        ret: f64,
    }

    impl Host for Rec {
        fn call(&mut self, name: &str, args: &[Value]) -> Value {
            self.calls.push((name.to_string(), args.to_vec()));
            Value::Num(self.ret)
        }
    }

    #[test]
    fn audio_source_alias_normalizes_to_engine_kind() {
        assert_eq!(normalize_kind("AudioSource"), "Audio");
        assert_eq!(normalize_kind("audio"), "audio");
        assert_eq!(normalize_kind("BoxCollider"), "Collider");
    }

    #[test]
    fn sprite_aliases_normalize_to_sprite_not_mesh() {
        // 契约 4.4：SpriteRenderer 从 Mesh 改为 Sprite。
        assert_eq!(normalize_kind("SpriteRenderer"), "Sprite");
        assert_eq!(normalize_kind("spriterenderer"), "Sprite");
        assert_eq!(normalize_kind("Sprite"), "Sprite");
        assert_eq!(normalize_kind("sprite"), "Sprite");
        assert_eq!(normalize_kind("SpriteAnimation"), "SpriteAnimation");
        assert_eq!(normalize_kind("spriteanimation"), "SpriteAnimation");
        assert_eq!(normalize_kind("SpriteAnim"), "SpriteAnimation");
        assert_eq!(normalize_kind("spriteanim"), "SpriteAnimation");
        // 3D 网格渲染器仍归 Mesh，不能被上面的改动误伤。
        assert_eq!(normalize_kind("MeshRenderer"), "Mesh");
        assert_eq!(normalize_kind("meshrenderer"), "Mesh");
        assert_eq!(normalize_kind("SkinnedMeshRenderer"), "Mesh");
        assert_eq!(normalize_kind("skinnedmeshrenderer"), "Mesh");
        assert_eq!(normalize_kind("MeshFilter"), "Mesh");
    }

    #[test]
    fn unity_field_names_map_to_schema_names() {
        assert_eq!(normalize_field("loop"), "looping");
        assert_eq!(normalize_field("min_distance"), "min_dist");
        assert_eq!(normalize_field("max_distance"), "max_dist");
        assert_eq!(normalize_field("volume"), "volume");
    }

    #[test]
    fn play_failure_surfaces_missing_clip_hint() {
        let mut h = Rec { ret: 0.0, ..Default::default() };
        let err = dispatch_audio(&mut h, "play", 7, &[]).unwrap_err();
        assert!(err.contains("clip"), "错误必须指出缺 clip：{err}");
        assert_eq!(h.calls[0].0, "audio_play");
    }

    #[test]
    fn play_one_shot_requires_clip() {
        let mut h = Rec { ret: 1.0, ..Default::default() };
        assert!(dispatch_audio(&mut h, "play_one_shot", 1, &[]).is_err());
        dispatch_audio(&mut h, "play_one_shot", 1, &[Value::Str("hit.ogg".into())]).unwrap();
        assert_eq!(h.calls[0].0, "audio_play_one_shot");
        assert_eq!(h.calls[0].1[1].as_str(), "hit.ogg");
    }

    #[test]
    fn listener_volume_clamps() {
        let mut h = Rec { ret: 1.0, ..Default::default() };
        set_listener_volume(&mut h, 3.0);
        assert_eq!(h.calls[0].0, "set_audio_listener_volume");
        assert_eq!(h.calls[0].1[0].num(), 1.0);
    }
}
