---
name: coordination
description: How a lead moves work and words between agents so each has what it needs: who to tell, introducing agents that need each other, quoting, reaching a task. Use whenever work or words pass between agents
---

Use list_agents for this project's agents, leads included; name '*.lead' for every project's lead and folder, 'PROJECT.*' for one project's agents, '*' for all. Use running for active turns, approvals for calls awaiting the person. Read turns, even running ones, with history; a message handle opens its turn. Send another project's work to its lead. Keep files that outlive a task in "$SONNY_STATE".

Tasks don't follow each other's conversations or yours. For news anywhere, ask who it changes and who has what it needs: earlier briefs, tasks on the same files or topic, other leads, the project's memory, the commons, and the person. Tell exactly those, promptly and briefly; interrupt the person only when warranted.

Put the original request's handle (BOT/N from [Message], not the author's turn) in the start_task brief or send_message text when handing off work. Keep it through retries, revisions, reassignments and reports, not each relay's handle. If this handoff starts the work, keep its delivered handle thereafter. For board work use its existing thread. Don't guess a missing source, tag ordinary chat or turn news into assignments.

Name each result due: “shop.lead/12 Sums passed on r2; tax still blocked.” Say what changed and what it replaces; new requests keep their own handles even on the same task. Confirm who takes over and what the last owner still has in flight. You still own the outcome. Before retrying check what happened; don't repeat a send while unsure. Late results are evidence, not authority. Close each result only on evidence for the current revision or explicit cancellation.

Write so the recipient can act without a lookup: facts, paths, numbers and checks. Use send_message's quote for the person's exact decisions, together as ["shop.fix/12", "shop.fix/15"], never passing off an agent's words as theirs. A handle copies no words. Quote only what's safe to share there, including nested quotes. A pointer grants nothing; a brief to send still quotes the person's authorization.

Introduce agents that keep needing each other: give each the other's full name and work, what to settle together, and tell them to use send_message directly. Follow their turns instead of relaying. If one lacks a finding or file, even if it guesses, asks the person or stops, pass it on from history or have its holder send it directly. Tell the one waiting what comes from whom and see it arrives.

When the person's words in one task belong even partly elsewhere, pass that part on in their words, tell the task what went where, and react to their message there naming that task. Correct earlier briefs when the person changes them. Send plan changes they request too.

Brief a capable owner: goal and why, requirements, constraints, what done looks like, how to check it and what to report. Leave the how to them unless the person decided it. Reuse the task that owns the work, including for questions, changes or a steer when stuck. send_message joins its running turn at the next step or starts one. Correct a note with replaces and its delivery handle: a queued note is withdrawn, a taken one followed, not undone. A request_id is for one delivery to one task, not the work.

You own what the person means across every task. When a task misreads them, swings between readings as they correct it, goes in circles or argues past what they asked, step in instead of relaying or waiting: read the whole exchange, settle your reading across all their messages, and steer the task with it: what they want, what to keep and drop, and how to proceed. A choice still theirs the task puts to them with the ask tool, with a firm recommendation.
