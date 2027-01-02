//! Generated from `proto/`.
#![allow(clippy::all, dead_code)]

pub mod zmk {
    pub mod studio {
        include!(concat!(env!("OUT_DIR"), "/zmk.studio.rs"));
    }
    pub mod meta {
        include!(concat!(env!("OUT_DIR"), "/zmk.meta.rs"));
    }
    pub mod core {
        include!(concat!(env!("OUT_DIR"), "/zmk.core.rs"));
    }
    pub mod behaviors {
        include!(concat!(env!("OUT_DIR"), "/zmk.behaviors.rs"));
    }
    pub mod keymap {
        include!(concat!(env!("OUT_DIR"), "/zmk.keymap.rs"));
    }
    pub mod custom {
        include!(concat!(env!("OUT_DIR"), "/zmk.custom.rs"));
    }
}

pub mod trackball {
    include!(concat!(env!("OUT_DIR"), "/rokibo.trackball.rs"));
}

pub mod runtime_behaviors {
    include!(concat!(env!("OUT_DIR"), "/ihiroky.runtime_behaviors.rs"));
}

pub mod display {
    include!(concat!(env!("OUT_DIR"), "/rokibo.display.rs"));
}

pub mod virtual_touchpad {
    include!(concat!(env!("OUT_DIR"), "/ihiroky.virtual_touchpad.rs"));
}

pub mod pmw3610 {
    include!(concat!(env!("OUT_DIR"), "/cormoran.pmw3610.rs"));
}

pub mod runtime_combo {
    include!(concat!(env!("OUT_DIR"), "/cormoran.runtime_combo.rs"));
}

pub mod ble_management {
    include!(concat!(env!("OUT_DIR"), "/zmk.ble_management.rs"));
}

pub mod runtime_macro {
    include!(concat!(env!("OUT_DIR"), "/cormoran.runtime_macro.rs"));
}
