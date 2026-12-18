/// How closely the environment should match the requirements.
#[derive(Debug, Clone, Copy)]
pub enum Modifications {
    /// Satisfy the requirements while keeping unrelated packages.
    Sufficient,
    /// Satisfy the requirements and remove extraneous packages.
    Exact,
}
