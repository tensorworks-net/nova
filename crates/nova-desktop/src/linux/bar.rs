use crate::graph;
use gtk::{gdk, glib, prelude::*, subclass::prelude::*};
use std::cell::RefCell;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Bar(pub(super) RefCell<Option<graph::Bar>>);

    #[glib::object_subclass]
    impl ObjectSubclass for Bar {
        const NAME: &'static str = "NovaBar";
        type Type = super::Bar;
        type ParentType = gtk::CellRenderer;
    }

    impl ObjectImpl for Bar {}

    impl CellRendererImpl for Bar {
        fn preferred_height<P: IsA<gtk::Widget>>(&self, _: &P) -> (i32, i32) {
            (graph::BAR_HEIGHT, graph::BAR_HEIGHT)
        }

        fn render<P: IsA<gtk::Widget>>(
            &self,
            dc: &gtk::cairo::Context,
            widget: &P,
            _: &gdk::Rectangle,
            area: &gdk::Rectangle,
            _: gtk::CellRendererState,
        ) {
            let value = self.0.borrow();
            let Some(bar) = value.as_ref() else { return };
            let (x, w, h) = (area.x() + 6, area.width() - 12, graph::BAR_HEIGHT);
            let y = area.y() + (area.height() - h) / 2;
            let text = widget.create_pango_layout(Some(&bar.label()));
            let (tw, th) = text.pixel_size();
            for (offset, width, back) in bar.segments(w) {
                let left = x + offset;
                let front = if back == graph::TRACK { (28, 40, 59) } else { (255, 255, 255) };
                let _ = dc.save();
                dc.rectangle(left.into(), y.into(), width.max(0).into(), h.into());
                dc.clip();
                dc.set_source_rgb(f64::from(back.0) / 255., f64::from(back.1) / 255., f64::from(back.2) / 255.);
                let _ = dc.paint();
                let wide = |n: u8| u16::from(n) * 257;
                let colors = gtk::pango::AttrList::new();
                colors.insert(gtk::pango::AttrColor::new_foreground(wide(front.0), wide(front.1), wide(front.2)));
                text.set_attributes(Some(&colors));
                let at = (x + (w - tw) / 2, y + (h - th + 1) / 2);
                gtk::render_layout(&widget.style_context(), dc, at.0.into(), at.1.into(), &text);
                let _ = dc.restore();
            }
        }
    }
}

glib::wrapper! {
    pub struct Bar(ObjectSubclass<imp::Bar>) @extends gtk::CellRenderer;
}

impl Bar {
    pub fn new() -> Self {
        glib::Object::new()
    }

    pub fn set(&self, value: Option<graph::Bar>) {
        self.imp().0.replace(value);
    }
}
