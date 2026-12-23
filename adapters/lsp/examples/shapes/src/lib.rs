pub struct Circle(pub f64);
pub struct Square(pub f64);

impl Circle {
    pub fn area(&self) -> f64 {
        std::f64::consts::PI * self.0 * self.0
    }
}

impl Square {
    pub fn area(&self) -> f64 {
        self.0 * self.0
    }
}
