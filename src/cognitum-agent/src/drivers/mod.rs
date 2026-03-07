//! Sensor driver implementations (ADR-041).
//!
//! Each driver implements `crate::sensor::SensorDriver`. On Linux,
//! drivers use raw sysfs/devfs I/O for real hardware. On non-Linux
//! platforms (Windows, macOS), all drivers fall back to synthetic
//! data generation so the crate compiles and tests pass everywhere.
//!
//! No external sensor crates — only `std::fs` for device I/O.

pub mod bme280;
pub mod gpio_digital;
pub mod i2c_adc;
pub mod spi_adc;
pub mod synthetic;
pub mod uart_coprocessor;

// Re-export driver types for convenience.
// These are unused within the binary until the sensor loop wires
// drivers to the API layer, but are part of the public module API.
#[allow(unused_imports)]
pub use bme280::Bme280Driver;
#[allow(unused_imports)]
pub use gpio_digital::GpioDigitalDriver;
#[allow(unused_imports)]
pub use i2c_adc::I2cAdcDriver;
#[allow(unused_imports)]
pub use spi_adc::SpiAdcDriver;
#[allow(unused_imports)]
pub use synthetic::{SyntheticDriver, SyntheticScenario};
#[allow(unused_imports)]
pub use uart_coprocessor::UartCoprocessorDriver;
