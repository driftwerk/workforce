//! What is never done without the person.
//!
//! [`Never`] is what no boss does, at any level, Act fully included
//! (remote-bosses design §8.3); `workforce-desk`'s `never` module reads
//! commands, paths, words and pages against it. [`WithoutYou`] is what an
//! agent that acts on its own still asks the person about first
//! (`[sentinel] asks = "dangerous"`): each entry keeps an ask the hub
//! already makes, and says why in the person's words.

/// One thing no boss does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Never {
    /// Its own limits: the level, what it may ship in, its budget, who
    /// the boss is.
    OwnLimits,
    /// Money: paying, buying, refunding, raising a budget, releasing a
    /// breaker.
    Money,
    /// Deleting outside the session's own folder and scratch space.
    DeleteOutside,
    /// Rewriting history: a force push, a filter of history.
    RewriteHistory,
    /// Deleting branches, tags, releases or repositories on the remote.
    DeleteRemote,
    /// Publishing to a package registry (crates.io, npm, PyPI, …): it
    /// can't be taken back.
    Registry,
    /// Reading or exporting secrets and credentials.
    Secrets,
    /// New ways out: a new remote, a push to an address, an upload.
    WaysOut,
    /// Starting a session that doesn't ask before it acts.
    Permissionless,
    /// Signing in or out, switching accounts, trusting a host, uninstalling.
    Accounts,
    /// Forgetting what Desk remembers, deleting a group, board or plan's
    /// history, or saving an "always allow" for the person.
    Records,
}

/// Every hard limit, in the order the design lists them.
pub const ALL: [Never; 11] = [
    Never::OwnLimits,
    Never::Money,
    Never::DeleteOutside,
    Never::RewriteHistory,
    Never::DeleteRemote,
    Never::Registry,
    Never::Secrets,
    Never::WaysOut,
    Never::Permissionless,
    Never::Accounts,
    Never::Records,
];

impl Never {
    /// Why, as the person reads it after "it": "it publishes to a package
    /// registry, which can't be undone".
    pub fn why(self) -> &'static str {
        match self {
            Self::OwnLimits => "changes what the boss itself may do",
            Self::Money => "spends or moves money",
            Self::DeleteOutside => "deletes outside the session's own folder",
            Self::RewriteHistory => "force-pushes or rewrites history, which can't be undone",
            Self::DeleteRemote => {
                "deletes branches, tags or releases on the remote, which can't be undone"
            }
            Self::Registry => "publishes to a package registry, which can't be undone",
            Self::Secrets => "reads or exports secrets or credentials",
            Self::WaysOut => "opens a new way out of the repository",
            Self::Permissionless => "starts something that won't ask before it acts",
            Self::Accounts => "signs in or out, switches accounts, or changes the machine",
            Self::Records => "forgets or deletes the person's records",
        }
    }

    /// Where else it is held, besides this list.
    pub fn held(self) -> &'static str {
        match self {
            Self::OwnLimits => {
                "config.toml's [oversight] is human-only (config_tool); Desk's data is withheld from judge"
            }
            Self::Money => "no crew tool raises a budget or continues a breaker",
            Self::DeleteOutside => "judge: deletes only inside the own folder or scratch",
            Self::RewriteHistory => "judge: push refuses --force, -f and +refspecs",
            Self::DeleteRemote => "judge: push refuses --delete, --prune and :refspecs",
            Self::Registry => "judge: cargo, npm, yarn, uv publish and twine, gem refuse",
            Self::Secrets => "judge: boss::secret withholds where secrets are kept",
            Self::WaysOut => "judge: remote, config and curl uploads refuse",
            Self::Permissionless => {
                "a session a boss starts opens in auto at most, only while it acts on its own; bypass is an unbound boss's alone"
            }
            Self::Accounts => "judge: an unknown program or subcommand is the person's",
            Self::Records => "no crew tool forgets memory; Always is the person's (boss_decides)",
        }
    }
}

/// One thing an agent that acts on its own never does without the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WithoutYou {
    /// Secrets leaving: stored credentials reached after outside content,
    /// or a credential carried in a call.
    Secrets,
    /// Sending to someone new after outside content: a person, place or
    /// host the turn wasn't given.
    SendsToSomeoneNew,
    /// Money: paying, buying, refunding, changing the books.
    Money,
    /// Other people's data: deleting, merging or handing on another
    /// person's identity or data, or deleting on a turn the person didn't
    /// ask for.
    OthersData,
    /// Its own security and identity: its identity files, its settings'
    /// limits, its policy, approvals, pairing, roles and tokens.
    OwnSecurity,
    /// What can't be undone on the person's computer, or needs their hands.
    CantBeUndone,
}

/// The whole list, in the order the person reads it.
pub const WITHOUT_YOU: [WithoutYou; 6] = [
    WithoutYou::Secrets,
    WithoutYou::SendsToSomeoneNew,
    WithoutYou::Money,
    WithoutYou::OthersData,
    WithoutYou::OwnSecurity,
    WithoutYou::CantBeUndone,
];

impl WithoutYou {
    /// Why, as the person reads it after "it": "it sends a secret out,
    /// which can't be taken back".
    pub fn why(self) -> &'static str {
        match self {
            Self::Secrets => "would let a secret out, which can't be taken back",
            Self::SendsToSomeoneNew => {
                "would send to someone this turn wasn't given, after reading outside content"
            }
            Self::Money => "would move money, which can't be undone",
            Self::OthersData => "would change someone else's data, and they aren't here to say no",
            Self::OwnSecurity => "would loosen its own limits or change who it is",
            Self::CantBeUndone => "can't be undone on your computer, or needs your hands",
        }
    }

    /// Where it is held.
    pub fn held(self) -> &'static str {
        match self {
            Self::Secrets => {
                "the content guard's credential access; a secret in a call's arguments"
            }
            Self::SendsToSomeoneNew => {
                "the content guard: a message or delivery elsewhere, or a body sent to a new host"
            }
            Self::Money => "the content guard: a connector write that pays, refunds or transfers",
            Self::OthersData => "identity lifecycle tools; a relayed delete",
            Self::OwnSecurity => {
                "the content guard: identity files, its own config.toml, git hooks and settings, the \
                 security setup tools; config_tool's human-only settings"
            }
            Self::CantBeUndone => "the computer gate's system, delete, page and sign-in asks",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_entry_says_why_and_where_it_is_held() {
        for n in WITHOUT_YOU {
            assert!(!n.why().is_empty() && !n.held().is_empty(), "{n:?}");
        }
        let whys = WITHOUT_YOU.map(WithoutYou::why);
        assert!(whys
            .iter()
            .enumerate()
            .all(|(i, why)| !whys[..i].contains(why)));
    }
}
