//! Session-only state for the Global Sentinel-1 SAR and Orbital InSAR layers.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SarKind {
    #[default]
    Coherence12,
    Backscatter,
}

impl SarKind {
    pub const ALL: [Self; 2] = [Self::Coherence12, Self::Backscatter];

    pub fn id(self) -> &'static str {
        match self {
            Self::Coherence12 => "coh12",
            Self::Backscatter => "amp",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Coherence12 => "12-day Coherence (VV)",
            Self::Backscatter => "Radar Backscatter (VV)",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Coherence12 => {
                "Sentinel-1 12-day interferometric phase coherence (0–1). Highlights rigid rock, concrete & persistent scatterers."
            }
            Self::Backscatter => {
                "Sentinel-1 C-band VV backscatter (−28 to +10 dB). Highlights surface roughness, ridges & built structure."
            }
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        match s {
            "coh12" | "coherence" => Some(Self::Coherence12),
            "amp" | "backscatter" => Some(Self::Backscatter),
            _ => None,
        }
    }
}

pub struct SarState {
    pub enabled: bool,
    pub kind: SarKind,
    pub opacity: f32,
}

impl Default for SarState {
    fn default() -> Self {
        Self {
            enabled: false,
            kind: SarKind::Coherence12,
            opacity: 0.85,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum InsarScale {
    Fine10,
    #[default]
    Standard25,
    Wide100,
}

impl InsarScale {
    pub const ALL: [Self; 3] = [Self::Fine10, Self::Standard25, Self::Wide100];

    pub fn limit_mm_yr(self) -> f32 {
        match self {
            Self::Fine10 => 10.0,
            Self::Standard25 => 25.0,
            Self::Wide100 => 100.0,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Fine10 => "±10 mm/yr (subtle)",
            Self::Standard25 => "±25 mm/yr (standard)",
            Self::Wide100 => "±100 mm/yr (extreme bowls)",
        }
    }
}

pub struct InsarState {
    pub enabled: bool,
    pub scale: InsarScale,
    pub opacity: f32,
}

impl Default for InsarState {
    fn default() -> Self {
        Self {
            enabled: false,
            scale: InsarScale::Standard25,
            opacity: 0.88,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VdiPolarity {
    #[default]
    All,
    VoidOnly,
    RigidOnly,
}

impl VdiPolarity {
    pub const ALL: [Self; 3] = [Self::All, Self::VoidOnly, Self::RigidOnly];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "Both (±VDI)",
            Self::VoidOnly => "Void / Soft (+VDI)",
            Self::RigidOnly => "Rigid / Dense (−VDI)",
        }
    }
}

pub struct VdiState {
    pub enabled: bool,
    pub polarity: VdiPolarity,
    pub min_sigma: f32,
    pub min_concordance: u8,
    pub min_modalities: u8,
    pub opacity: f32,
}

impl Default for VdiState {
    fn default() -> Self {
        Self {
            enabled: false,
            polarity: VdiPolarity::All,
            min_sigma: 0.25,
            min_concordance: 0,
            min_modalities: 1,
            opacity: 0.88,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sar_and_insar_defaults_are_off_and_ids_roundtrip() {
        let sar = SarState::default();
        assert!(!sar.enabled);
        assert_eq!(sar.kind, SarKind::Coherence12);
        for kind in SarKind::ALL {
            assert_eq!(SarKind::from_id(kind.id()), Some(kind));
        }
        let insar = InsarState::default();
        assert!(!insar.enabled);
        assert_eq!(insar.scale.limit_mm_yr(), 25.0);
        let vdi = VdiState::default();
        assert!(!vdi.enabled);
        assert_eq!(vdi.polarity, VdiPolarity::All);
    }
}
