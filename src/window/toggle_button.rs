use gtk::{glib, prelude::*, subclass::prelude::*};

use std::cell::{OnceCell, RefCell};

mod imp {
    use super::*;

    #[derive(Debug, Default, glib::Properties)]
    #[properties(wrapper_type = super::ToggleButton)]
    pub struct ToggleButton {
        /// Icon name to show on un-toggled state
        #[property(get, set = Self::set_default_icon_name, explicit_notify)]
        pub(super) default_icon_name: RefCell<String>,
        /// Icon name to show on toggled state
        #[property(get, set = Self::set_toggled_icon_name, explicit_notify)]
        pub(super) toggled_icon_name: RefCell<String>,
        /// Tooltip text to show on un-toggled state
        #[property(get, set = Self::set_default_tooltip_text, explicit_notify)]
        pub(super) default_tooltip_text: RefCell<String>,
        /// Tooltip text to show on toggled state
        #[property(get, set = Self::set_toggled_tooltip_text, explicit_notify)]
        pub(super) toggled_tooltip_text: RefCell<String>,
        /// Caption shown below the icon. No caption if empty.
        #[property(get, set = Self::set_text, explicit_notify)]
        pub(super) text: RefCell<String>,

        pub(super) content: OnceCell<(gtk::Image, gtk::Label)>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ToggleButton {
        const NAME: &'static str = "SnapgifToggleButton";
        type Type = super::ToggleButton;
        type ParentType = gtk::ToggleButton;
    }

    #[glib::derived_properties]
    impl ObjectImpl for ToggleButton {}

    impl WidgetImpl for ToggleButton {}
    impl ButtonImpl for ToggleButton {}

    impl ToggleButtonImpl for ToggleButton {
        fn toggled(&self) {
            let obj = self.obj();

            obj.update_icon_name();
            obj.update_tooltip_text();

            self.parent_toggled();
        }
    }

    impl ToggleButton {
        fn set_text(&self, text: String) {
            let obj = self.obj();

            if text == obj.text().as_str() {
                return;
            }

            self.text.replace(text);
            obj.update_icon_name();
            obj.notify_text();
        }

        fn set_default_icon_name(&self, default_icon_name: String) {
            let obj = self.obj();

            if default_icon_name == obj.default_icon_name().as_str() {
                return;
            }

            self.default_icon_name.replace(default_icon_name);
            obj.update_icon_name();
            obj.notify_default_icon_name();
        }

        fn set_toggled_icon_name(&self, toggled_icon_name: String) {
            let obj = self.obj();

            if toggled_icon_name == obj.toggled_icon_name().as_str() {
                return;
            }

            self.toggled_icon_name.replace(toggled_icon_name);
            obj.update_icon_name();
            obj.notify_toggled_icon_name();
        }

        fn set_default_tooltip_text(&self, default_tooltip_text: String) {
            let obj = self.obj();

            if default_tooltip_text == obj.default_tooltip_text().as_str() {
                return;
            }

            self.default_tooltip_text.replace(default_tooltip_text);
            obj.update_tooltip_text();
            obj.notify_default_tooltip_text();
        }

        fn set_toggled_tooltip_text(&self, toggled_tooltip_text: String) {
            let obj = self.obj();

            if toggled_tooltip_text == obj.toggled_tooltip_text().as_str() {
                return;
            }

            self.toggled_tooltip_text.replace(toggled_tooltip_text);
            obj.update_tooltip_text();
            obj.notify_toggled_tooltip_text();
        }
    }
}

glib::wrapper! {
    /// A toggle button that shows different icons and tooltips depending on the state.
    ///
    /// Note: `icon-name` and `tooltip-text` must not be set directly.
     pub struct ToggleButton(ObjectSubclass<imp::ToggleButton>)
        @extends gtk::Widget, gtk::Button, gtk::ToggleButton,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Actionable;
}

impl ToggleButton {
    pub fn new() -> Self {
        glib::Object::new()
    }

    fn update_icon_name(&self) {
        let icon_name = if self.is_active() {
            self.toggled_icon_name()
        } else {
            self.default_icon_name()
        };

        let text = self.text();
        if text.is_empty() {
            self.set_icon_name(&icon_name);
            return;
        }

        let (image, label) = self.imp().content.get_or_init(|| {
            let image = gtk::Image::new();
            let label = gtk::Label::builder()
                .css_classes(["caption"])
                .wrap(true)
                .justify(gtk::Justification::Center)
                .build();
            let vbox = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(6)
                .margin_top(6)
                .margin_bottom(6)
                .valign(gtk::Align::Center)
                .build();
            vbox.append(&image);
            vbox.append(&label);
            self.set_child(Some(&vbox));
            (image, label)
        });
        image.set_icon_name(Some(&icon_name));
        label.set_label(&text);
    }

    fn update_tooltip_text(&self) {
        let tooltip_text = if self.is_active() {
            self.toggled_tooltip_text()
        } else {
            self.default_tooltip_text()
        };
        self.set_tooltip_text(if tooltip_text.is_empty() {
            None
        } else {
            Some(&tooltip_text)
        });
    }
}
