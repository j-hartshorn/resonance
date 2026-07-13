use ratatui::style::Color;

#[derive(Clone, Copy)]
pub struct Palette {
    pub input: Color,
    pub output: Color,
    pub combined: Color,
}

pub const TIDE: Palette = Palette {
    input: Color::Rgb(0x3e, 0x9b, 0x8e),
    output: Color::Rgb(0xc6, 0x9a, 0x58),
    combined: Color::Rgb(0x8d, 0x9c, 0x77),
};

#[allow(dead_code)]
pub const DUSK: Palette = Palette {
    input: Color::Rgb(0x6d, 0x86, 0xb6),
    output: Color::Rgb(0xc3, 0x7f, 0x5d),
    combined: Color::Rgb(0x9b, 0x85, 0x8d),
};

#[allow(dead_code)]
pub const FERN: Palette = Palette {
    input: Color::Rgb(0x7d, 0x9d, 0x63),
    output: Color::Rgb(0xbf, 0x87, 0xa1),
    combined: Color::Rgb(0xa0, 0x94, 0x84),
};

#[allow(dead_code)]
pub const ION: Palette = Palette {
    input: Color::Rgb(0x8b, 0x87, 0xc6),
    output: Color::Rgb(0xb3, 0xa0, 0x5a),
    combined: Color::Rgb(0x9e, 0x96, 0x97),
};

#[allow(dead_code)]
pub const HALO: Palette = Palette {
    input: Color::Rgb(0x4f, 0x9d, 0xb2),
    output: Color::Rgb(0xcd, 0x81, 0x72),
    combined: Color::Rgb(0x99, 0x92, 0x94),
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tide_values() {
        assert_eq!(TIDE.input, Color::Rgb(0x3e, 0x9b, 0x8e));
        assert_eq!(TIDE.output, Color::Rgb(0xc6, 0x9a, 0x58));
        assert_eq!(TIDE.combined, Color::Rgb(0x8d, 0x9c, 0x77));
    }

    #[test]
    fn dusk_values() {
        assert_eq!(DUSK.input, Color::Rgb(0x6d, 0x86, 0xb6));
        assert_eq!(DUSK.output, Color::Rgb(0xc3, 0x7f, 0x5d));
        assert_eq!(DUSK.combined, Color::Rgb(0x9b, 0x85, 0x8d));
    }

    #[test]
    fn fern_values() {
        assert_eq!(FERN.input, Color::Rgb(0x7d, 0x9d, 0x63));
        assert_eq!(FERN.output, Color::Rgb(0xbf, 0x87, 0xa1));
        assert_eq!(FERN.combined, Color::Rgb(0xa0, 0x94, 0x84));
    }

    #[test]
    fn ion_values() {
        assert_eq!(ION.input, Color::Rgb(0x8b, 0x87, 0xc6));
        assert_eq!(ION.output, Color::Rgb(0xb3, 0xa0, 0x5a));
        assert_eq!(ION.combined, Color::Rgb(0x9e, 0x96, 0x97));
    }

    #[test]
    fn halo_values() {
        assert_eq!(HALO.input, Color::Rgb(0x4f, 0x9d, 0xb2));
        assert_eq!(HALO.output, Color::Rgb(0xcd, 0x81, 0x72));
        assert_eq!(HALO.combined, Color::Rgb(0x99, 0x92, 0x94));
    }
}
