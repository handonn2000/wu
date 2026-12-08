// Tests for the `plugin_unscoped_global` lint. The test crate is named after this file, so it
// counts as a plugin crate.

#![allow(unused)]

extern crate gpui;

use gpui::*;

#[derive(Default)]
struct Settings;

// ============================================================
// SHOULD WARN — GPUI globals set from a plugin crate
// ============================================================

fn init(cx: &mut App) {
    cx.set_global(Settings);
    cx.default_global::<Settings>();
}

// ============================================================
// SHOULD NOT WARN — a method of the same name on another type
// ============================================================

struct Registry;

impl Registry {
    fn set_global(&mut self, _value: u8) {}
}

fn configure(registry: &mut Registry) {
    registry.set_global(1);
}

fn main() {}
