//! Linux: keeps the release binary running on older distributions than the one it was built
//! on. glibc 2.35 and 2.43 gave `hypot`, `hypotf`, `atan2f` and `log10f` new symbol versions, so
//! a build on a current distribution (Arch, glibc 2.43) asked for glibc 2.43 just for these and
//! would not start on Ubuntu 24.04 (2.39) or Fedora 41 (2.40). Defined here (the `libm` crate,
//! musl's math in Rust), the executable's own definitions satisfy every caller, std and egui
//! included, and nothing is imported from libm at those versions: the binary needs glibc 2.34
//! (`scripts/package.sh` prints the version into VERSION.txt).

#[no_mangle]
pub extern "C" fn atan2f(y: f32, x: f32) -> f32 {
    libm::atan2f(y, x)
}

#[no_mangle]
pub extern "C" fn log10f(x: f32) -> f32 {
    libm::log10f(x)
}

#[no_mangle]
pub extern "C" fn hypot(x: f64, y: f64) -> f64 {
    libm::hypot(x, y)
}

#[no_mangle]
pub extern "C" fn hypotf(x: f32, y: f32) -> f32 {
    libm::hypotf(x, y)
}

#[cfg(test)]
mod tests {
    #[test]
    fn math_still_works() {
        assert!((f32::atan2(1.0, 1.0) - std::f32::consts::FRAC_PI_4).abs() < 1e-6);
        assert!((1000f32.log10() - 3.0).abs() < 1e-6);
        assert_eq!(3f64.hypot(4.0), 5.0);
        assert_eq!(3f32.hypot(4.0), 5.0);
    }
}
