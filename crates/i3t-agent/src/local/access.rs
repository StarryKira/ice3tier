//! 本机 RPC 的授权：连上来的是谁（[`Identity`]），能做什么（[`Role`]）。
//!
//! 身份由操作系统给，伪造不了：Unix 上是套接字对端的 uid 和组，Windows 上是管道客户端的令牌。角色按这个定：
//!
//! - admin：root、Core 自己的账户；Windows 上还有 SYSTEM，和令牌里 Administrators 组已启用（提权）的。不用列。
//! - operator、reader：`config.toml` 的 `[local]` 里列出的账户，或者列出的组的成员。
//! - 别人：握手被拒。
//!
//! `[local]` 里的名字在启动时解析成 uid、gid 或者 SID（[`principal`](super::platform::principal)），解析不了的记一条
//! 警告、忽略。之后按解析出的编号比，不按名字比：改名、同名的新账户都不会顶替原来的那个。

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

pub use i3t_model::local::Role;

use super::platform;
use crate::config::LocalAccess;
use crate::texts::texts;

/// `[local]` 里的一项：账户，或者 `group:组名`。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Account {
    /// 账户名；Windows 上也可以是 `域\账户` 或者 SID。
    User(String),
    /// 这个组的成员。
    Group(String),
}

impl Account {
    const GROUP_PREFIX: &'static str = "group:";
}

/// 配置文件和命令行上的写法：账户名，或者 `group:组名`。
impl FromStr for Account {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (account, name) = match text.strip_prefix(Self::GROUP_PREFIX) {
            Some(name) => (Self::Group(name.to_owned()), name),
            None => (Self::User(text.to_owned()), text),
        };
        let usable = !name.is_empty() && name.trim() == name && !name.chars().any(char::is_control);
        if !usable {
            anyhow::bail!((texts().bad_account)(text));
        }
        Ok(account)
    }
}

impl fmt::Display for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::User(name) => f.write_str(name),
            Self::Group(name) => write!(f, "{}{name}", Self::GROUP_PREFIX),
        }
    }
}

/// 连上来的是谁。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Identity {
    /// 一个账户一个，限制每个账户的连接数用：Unix 上是 `u:<uid>`，Windows 上是账户的 SID。
    pub(crate) key: String,
    /// 写进日志、错误说明的：账户名和编号。
    pub(crate) display: String,
    /// 账户本身和它所在的组（Windows 上只算已启用的），写法和 [`platform::principal`] 解析出来的一样。
    pub(crate) principals: Vec<String>,
    /// root、Core 自己的账户；Windows 上还有 SYSTEM 和 Administrators 组已启用的。
    pub(crate) admin: bool,
}

/// 解析好的 `[local]`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Access {
    readers: HashSet<String>,
    operators: HashSet<String>,
}

impl Access {
    /// 把 `[local]` 里的名字解析成编号。解析不了的记一条警告、忽略。
    pub(crate) fn resolve(config: &LocalAccess) -> Self {
        let resolve = |entries: &[String]| -> HashSet<String> {
            entries
                .iter()
                .filter_map(|entry| {
                    let account = match entry.parse::<Account>() {
                        Ok(account) => account,
                        Err(error) => {
                            tracing::warn!(entry, "[local] 中的这一项写法不对，已忽略：{error:#}");
                            return None;
                        }
                    };
                    match platform::principal(&account) {
                        Ok(Some(principal)) => Some(principal),
                        Ok(None) => {
                            tracing::warn!(entry, "[local] 中的这一项找不到对应的账户或组，已忽略");
                            None
                        }
                        Err(error) => {
                            tracing::warn!(entry, %error, "[local] 中的这一项无法解析，已忽略");
                            None
                        }
                    }
                })
                .collect()
        };
        Self { readers: resolve(&config.readers), operators: resolve(&config.operators) }
    }

    /// 测试用：直接给编号。
    #[cfg(test)]
    pub(crate) fn of(readers: &[&str], operators: &[&str]) -> Self {
        let set = |entries: &[&str]| entries.iter().map(|&entry| entry.to_owned()).collect();
        Self { readers: set(readers), operators: set(operators) }
    }

    /// 列出了组（Unix 上要查对端所在的组）。
    pub(crate) fn has_groups(&self) -> bool {
        self.readers.iter().chain(&self.operators).any(|principal| principal.starts_with("g:"))
    }

    /// `who` 的角色；没有授权时是 `None`。
    pub(crate) fn role(&self, who: &Identity) -> Option<Role> {
        let listed = |set: &HashSet<String>| who.principals.iter().any(|principal| set.contains(principal));
        if who.admin {
            Some(Role::Admin)
        } else if listed(&self.operators) {
            Some(Role::Operator)
        } else if listed(&self.readers) {
            Some(Role::Reader)
        } else {
            None
        }
    }
}

/// 账户现在解析成什么（`i3t local list` 用）：Unix 上是 `u:<uid>`、`g:<gid>`，Windows 上是 SID。找不到时是 `None`。
///
/// # Errors
///
/// 查询账户数据库出错。
pub fn resolve(account: &Account) -> std::io::Result<Option<String>> {
    platform::principal(account)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn someone(principals: &[&str], admin: bool) -> Identity {
        Identity {
            key: principals[0].to_owned(),
            display: principals[0].to_owned(),
            principals: principals.iter().map(|&principal| principal.to_owned()).collect(),
            admin,
        }
    }

    #[test]
    fn accounts_are_written_as_a_name_or_a_group() {
        assert_eq!("alice".parse::<Account>().unwrap(), Account::User("alice".into()));
        assert_eq!(r"PC\alice".parse::<Account>().unwrap(), Account::User(r"PC\alice".into()));
        assert_eq!("group:staff".parse::<Account>().unwrap(), Account::Group("staff".into()));
        assert_eq!(Account::Group("staff".into()).to_string(), "group:staff");
        for bad in ["", "group:", " alice", "alice\n", "group: staff"] {
            assert!(bad.parse::<Account>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_role_comes_from_the_strongest_listing_and_nobody_else_gets_in() {
        let access = Access::of(&["u:1001", "g:50"], &["u:1002", "g:60"]);
        assert_eq!(access.role(&someone(&["u:1001", "g:20"], false)), Some(Role::Reader));
        assert_eq!(access.role(&someone(&["u:1003", "g:20", "g:50"], false)), Some(Role::Reader), "组的成员");
        assert_eq!(access.role(&someone(&["u:1002", "g:50"], false)), Some(Role::Operator));
        assert_eq!(access.role(&someone(&["u:1001", "g:60"], false)), Some(Role::Operator), "两边都有时取高的");
        assert_eq!(access.role(&someone(&["u:1004", "g:20"], false)), None);
        assert_eq!(access.role(&someone(&["u:0"], true)), Some(Role::Admin), "不用列");
        assert_eq!(Access::default().role(&someone(&["u:1001"], false)), None, "默认谁也不列");
    }
}
