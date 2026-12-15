//! M4 交付物展台模块：零记账磁盘交付物自动发现与导演红笔批注落盘/续聊提示生成。

pub mod annotation;
pub mod deliverables;

pub use annotation::{
    DirectorAnnotation, NewAnnotation, NormalizedRegion, format_annotation_prompt,
    list_annotations, record_annotation,
};
pub use deliverables::{
    DeliverableItem, DeliverableKind, ResolvedDeliverableFile, resolve_member_deliverable,
    scan_session_deliverables,
};
