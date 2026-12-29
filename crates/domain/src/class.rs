/// How much agent a task gets, from the most capable to the quickest and
/// cheapest. Agents of one class can stand in for each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Deep,
    Standard,
    Light,
    Fast,
}

impl Class {
    pub const ALL: [Class; 4] = [Class::Deep, Class::Standard, Class::Light, Class::Fast];

    pub fn parse(name: &str) -> Option<Class> {
        Class::ALL.into_iter().find(|class| class.as_str() == name)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Class::Deep => "deep",
            Class::Standard => "standard",
            Class::Light => "light",
            Class::Fast => "fast",
        }
    }
}
