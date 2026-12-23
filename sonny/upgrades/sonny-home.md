Feature: Sonny's own home
Sonny's home moved from `~/.agent` to `~/.sonny`, and `agent` typed in a shell now keeps a home of its own in `~/.agent`. Sonny moved its own files, the stores, the worktrees, the automations and the paths in `config.toml` itself. It left alone what the person wrote elsewhere.

Look through the person's own files for `~/.agent` or `$HOME/.agent` where they mean Sonny's home: their shell startup files (`~/.zshrc`, `~/.zprofile`, `~/.zshenv`, `~/.bashrc`, `~/.bash_profile`, `~/.profile`, fish's `config.fish`), their crontab, and scripts of theirs that run `~/.agent/automation` or `~/.agent/memory` or read `~/.agent/keys/env`. List each file and line for the person, and offer to change them to `~/.sonny`. Change none without their yes.
