impl CommandHandler {
    fn exec_help(&self) -> String {
        [
            "== Zoho Books MUD — Realms & Commands ==",
            "Realms (use 'go <citadel|vault|sanctum>'):",
            "  Invoice Citadel  Revenue bastion for client invoices ('forge', +25 XP).",
            "  Expense Vault    Treasury chamber for vendor & ops expenses ('tithe', +20 XP).",
            "  Ledger Sanctum   Archival hall for reconciliation, exports, & compaction.",
            "",
            "Accounting & Queue (redb):",
            "  forge <customer> <amount> <desc>   Queue offline Zoho invoice (+25 XP on sync)",
            "  tithe <account> <amount> <desc>    Queue offline Zoho expense (+20 XP on sync)",
            "  sync                               Flush pending drafts to Zoho Books now",
            "  cache                              Pull Zoho contacts & accounts into redb",
            "  roster [customers|accounts] [q]    List/filter cached Zoho aliases & IDs",
            "",
            "Realm & Inspection:",
            "  look [alias]                       Inspect current room, queue, & cached ID",
            "  go <citadel|vault|sanctum>         Move between accounting realm zones",
            "  audit [count]                      Show recent fjall audit_log events",
            "  status                             Show paths, OAuth expiry, redb & fjall stats",
            "",
            "History, Export & Maintenance:",
            "  history [N | clear | limit <N>]    View, prune, or wipe saved command history",
            "  export <json|csv> [path] [limit]   Export fjall audit_log to export_dir",
            "  compact                            Sync & compact fjall LSM partitions",
            "  clear                              Clear local TUI multi-line output buffer",
            "  quit | exit                        Exit the MUD (runs --compact-on-exit if set)",
            "",
            "TUI Shortcuts: Ctrl+P/N history | Up/Dn/PgUp/PgDn scroll | End latest | Esc quit",
        ]
        .join("\n")
    }
}
