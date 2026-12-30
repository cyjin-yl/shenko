// SPDX-License-Identifier: MIT OR Apache-2.0
//! 纯确定性工具预览、历史小切与按行回读。原文、归档事务和权限检查归宿主所有。
#![forbid(unsafe_code)]

mod card;
mod cut;
pub mod ingress;
mod ingress_econ;
mod penro;
mod plan;
mod policy;
pub mod readback;

pub use ingress::{IngressInput, IngressPreview, preview};
pub use ingress_econ::IngressEconomics;
pub use penro::{
    PenroCompactConfig, PenroCompactPlugin, PenroCompactPolicy, POLICY_ID as PENRO_POLICY_ID,
};
pub use policy::{LiveCompactConfig, LiveCompactPlugin, LiveCompactPolicy, POLICY_ID};
pub use readback::{ReadLine, ReadPage, read_page};

#[cfg(test)]
mod tests;
