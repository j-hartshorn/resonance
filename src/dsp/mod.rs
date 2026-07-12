pub mod amplitude;
pub mod spectrum;

pub trait Visualiser {
    fn push_samples(&mut self, samples: &[f32]);
    fn tick(&mut self, width: usize) -> &[f32];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VisualMode {
    #[default]
    Spectrum,
    Amplitude,
}
