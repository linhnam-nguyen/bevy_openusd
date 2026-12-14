use serde::{Deserialize, Serialize};

/// Supported free-camera projection modes. A missing mode in the camera view
/// read model means the renderer has not published a supported projection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CameraProjectionMode {
    #[default]
    Perspective,
    Orthographic,
}

impl CameraProjectionMode {
    pub const fn alternate(self) -> Self {
        match self {
            Self::Perspective => Self::Orthographic,
            Self::Orthographic => Self::Perspective,
        }
    }
}

/// Renderer-neutral camera view state published by the authoritative
/// viewport camera. The existing orientation envelope also carries projection. The quaternion uses the conventional `[x, y, z, w]`
/// ordering used by Bevy and Web APIs.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CameraOrientationReadModel {
    pub rotation_xyzw: [f32; 4],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection: Option<CameraProjectionMode>,
}

impl CameraOrientationReadModel {
    pub const IDENTITY: Self = Self {
        rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
        projection: None,
    };

    pub fn from_rotation_xyzw(rotation: [f32; 4]) -> Option<Self> {
        if !rotation.iter().all(|value| value.is_finite()) {
            return None;
        }
        let length = rotation
            .iter()
            .map(|value| value * value)
            .sum::<f32>()
            .sqrt();
        if !length.is_finite() || length <= f32::EPSILON {
            return None;
        }
        Some(Self {
            rotation_xyzw: rotation.map(|value| value / length),
            projection: None,
        })
    }

    pub fn is_finite(&self) -> bool {
        self.rotation_xyzw.iter().all(|value| value.is_finite())
    }
}

impl Default for CameraOrientationReadModel {
    fn default() -> Self {
        Self::IDENTITY
    }
}

/// The six canonical camera directions exposed by the viewport ViewCube.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandardView {
    #[default]
    Front,
    Back,
    Left,
    Right,
    Top,
    Bottom,
}
