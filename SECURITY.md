# Security

Paraglide controls your mouse and keyboard and sends screenshots to a model provider. Please treat
bugs that could make it act without you meaning it to as security issues.

## Reporting

Use GitHub's private vulnerability reporting: the **Security** tab of this repository, then
**Report a vulnerability**. Please don't open a public issue for these.

Especially interested in:

- a way for on-screen content (a web page, an email, a document) to make Paraglide do something
  you did not ask for (prompt injection through the screenshot);
- a risky action (sending, deleting, paying, running a terminal command) that runs without asking;
- the kill switch (mouse into a screen corner) failing to stop it;
- keys, recordings or screenshots leaving your machine other than to the model provider you set.

## How it protects you today

- **Risky steps ask first**: a keyword list (send, delete, pay, sudo, ...), the model's own `RISKY`
  flag, and any Enter or Send while the request is about messaging someone.
- **Kill switch**: moving the mouse into any screen corner stops the current request.
- **Limits**: at most 5 model turns, 6 commands per turn and 60 seconds per request; a turn that
  repeats the last one stops it.
- **Dry-run by default**: nothing is clicked unless you pass `--live`.
- **Local data stays local**: logs, audio and screenshots are written under
  `~/.local/state/paraglide/` and never uploaded by Paraglide. Screenshots and your request are
  sent to the model provider you configure. Speech-to-text runs on your machine.
- API keys come from the environment, a `.env` file that git ignores, or the system keyring.

This is a proof of concept: the screen is untrusted input to the model, and these checks reduce
the risk but do not remove it. Don't leave it running live, unattended, on a machine with access
to things you can't afford to lose.
