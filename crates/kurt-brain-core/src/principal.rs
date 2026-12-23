//! Who is asking, and what they may touch. Delegated to Fang-proved `fang_kernel`.

use crate::fang_kernel;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    UserDecision,
    ObservedFact,
    Proposal,
}

impl Kind {
    pub fn as_code(self) -> u8 {
        match self {
            Kind::UserDecision => 0,
            Kind::ObservedFact => 1,
            Kind::Proposal => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Candidate,
    Verified,
    Stale,
    Superseded,
    Rejected,
}

impl Status {
    pub fn as_code(self) -> u8 {
        match self {
            Status::Candidate => 0,
            Status::Verified => 1,
            Status::Stale => 2,
            Status::Superseded => 3,
            Status::Rejected => 4,
        }
    }

    pub fn rank(self) -> u8 {
        fang_kernel::status_rank(self.as_code())
    }

    pub fn is_retrievable(self) -> bool {
        fang_kernel::is_status_retrievable(self.as_code())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Scope {
    Private { owner: String },
    Project { name: String },
}

impl Scope {
    pub fn label(&self) -> String {
        match self {
            Scope::Private { owner } => format!("private:{owner}"),
            Scope::Project { name } => format!("project:{name}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub id: String,
    pub projects: BTreeSet<String>,
    pub admin: bool,
}

impl Principal {
    pub fn new(
        id: impl Into<String>,
        projects: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            id: id.into(),
            projects: projects.into_iter().map(Into::into).collect(),
            admin: false,
        }
    }

    pub fn admin(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            projects: BTreeSet::new(),
            admin: true,
        }
    }

    pub fn may_read(&self, scope: &Scope) -> bool {
        match scope {
            Scope::Private { owner } => {
                fang_kernel::may_read_scope(self.admin, 0, &self.id == owner, false)
            }
            Scope::Project { name } => {
                fang_kernel::may_read_scope(self.admin, 1, false, self.projects.contains(name))
            }
        }
    }

    pub fn may_write(&self, scope: &Scope) -> bool {
        match scope {
            Scope::Private { owner } => {
                fang_kernel::may_write_scope(self.admin, 0, &self.id == owner, false)
            }
            Scope::Project { name } => {
                fang_kernel::may_write_scope(self.admin, 1, false, self.projects.contains(name))
            }
        }
    }
}
