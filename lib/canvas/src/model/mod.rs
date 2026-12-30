//! The canvas document as records, and the changes between its states.
//!
//! A document is a set of [`Shape`]s, the image [`Asset`]s they show and one
//! [`Meta`] record of document-wide settings. Nothing else is persisted: the
//! camera, the selection and the tool belong to whoever is looking.
//!
//! Every edit is a [`Change`]: an ordered batch of whole-record [`Op`]s.
//! [`Records::apply`] applies one and returns its inverse, which is all undo
//! needs, and a host serializing changes from several windows merges them by
//! record, the later write winning.
//!
//! Records serialize as JSON with camelCase keys ([`Snapshot::to_json`],
//! [`Change::to_json`]). Records decoded or imported from outside pass
//! through [`sanitize`], which documents the ranges every number is kept
//! in.
//!
//! # Example
//!
//! ```
//! use stencil_canvas::model::{Change, Ids, Kind, Op, Records, Shape, ZIndex};
//!
//! let mut ids = Ids::new(7);
//! let mut records = Records::default();
//! let shape = Shape::new(ids.mint(), ZIndex::first(), Kind::Group);
//! let undo = records.apply(&Change::from(Op::Put(shape.clone())));
//! assert_eq!(records.shape(shape.id), Some(&shape));
//! records.apply(&undo);
//! assert!(records.shape(shape.id).is_none());
//! ```

mod change;
mod id;
mod rich;
pub mod sanitize;
mod shape;
pub mod stx;
mod style;
mod zindex;

pub use change::{Change, CodecError, FORMAT, Op, Records, Snapshot};
pub use id::{AssetId, Id, Ids};
pub use rich::{Bold, BoldSpans, Styled};
pub use shape::{
	Arrow, Asset, Bind, Crop, Curve, Easing, Form, Geo, Image, Ink, InkPoint, Kind, Label, Line,
	Meta, Pen, Polygon, Pressure, Shape, Terminal, Text,
};
pub use style::{
	Align, Color, Dash, FillStyle, Head, Heads, Look, Paper, Route, Stroke, Swatch, TextStyle,
	VAlign,
};
pub use zindex::ZIndex;
