//! The shields in the sidebar.
use crate::shield::{outline, Motion, Point, Shields, FRAME, LINE, SIZE};
use gtk::{cairo, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

#[derive(Default)]
pub struct Areas {
    motion: Rc<RefCell<Motion>>,
    /// One for each index, hidden if that is not preserved.
    areas: RefCell<Vec<(String, gtk::DrawingArea)>>,
    moving: Cell<bool>,
}

fn trace(dc: &cairo::Context, points: &[Point]) {
    for (x, y) in points {
        dc.line_to(*x, *y);
    }
    dc.close_path();
}

fn draw(area: &gtk::DrawingArea, dc: &cairo::Context, motion: &Motion, id: &str) -> Result<(), cairo::Error> {
    let Some(picture) = motion.get(id) else { return Ok(()) };
    let color = area.style_context().color(area.state_flags());
    dc.set_source_rgba(color.red(), color.green(), color.blue(), color.alpha());
    dc.translate(0., (f64::from(area.allocated_height()) - SIZE) / 2.);
    dc.save()?;
    trace(dc, &outline());
    dc.clip();
    trace(dc, &picture.filling());
    dc.fill()?;
    dc.restore()?;
    trace(dc, &outline());
    dc.set_line_width(LINE);
    dc.set_line_join(cairo::LineJoin::Round);
    dc.stroke()
}

impl Areas {
    pub fn clear(&self) {
        self.areas.borrow_mut().clear();
    }

    pub fn add(&self, id: &str) -> gtk::DrawingArea {
        let area = gtk::DrawingArea::new();
        area.set_size_request(SIZE as i32, SIZE as i32);
        area.set_no_show_all(true);
        area.set_visible(self.motion.borrow().get(id).is_some());
        let (motion, name) = (self.motion.clone(), id.to_owned());
        area.connect_draw(move |area, dc| {
            if let Err(error) = draw(area, dc, &motion.borrow(), &name) {
                eprintln!("Shield: {error}");
            }
            glib::Propagation::Proceed
        });
        self.areas.borrow_mut().push((id.to_owned(), area.clone()));
        area
    }

    pub fn show(self: &Rc<Self>, shields: &Shields) {
        let still = gtk::Settings::default().is_some_and(|s| !s.is_gtk_enable_animations());
        self.motion.borrow_mut().set(shields, still);
        for (id, area) in &*self.areas.borrow() {
            area.set_visible(shields.contains_key(id));
            area.queue_draw();
        }
        if self.motion.borrow().is_moving() && !self.moving.replace(true) {
            let this = Rc::downgrade(self);
            glib::timeout_add_local(Duration::from_millis(FRAME.into()), move || {
                this.upgrade().map_or(glib::ControlFlow::Break, |this| this.step())
            });
        }
    }

    fn step(&self) -> glib::ControlFlow {
        let moved = self.motion.borrow_mut().step();
        self.areas.borrow().iter().filter(|(id, _)| moved.contains(id)).for_each(|(_, area)| area.queue_draw());
        self.moving.set(self.motion.borrow().is_moving());
        if self.moving.get() {
            glib::ControlFlow::Continue
        } else {
            glib::ControlFlow::Break
        }
    }
}
