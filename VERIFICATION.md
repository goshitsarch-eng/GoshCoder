# Acceptance plan

First compile valid and invalid transitions and run SDK probes. Then test the controller with disposable repositories and offline agents. Require a successful local integration and a failing run with bounded recovery. Exercise stale objects, denied state access, forged success, rejected review, cancellation, interrupted dispatch, corrupt records, concurrent locks, budget exhaustion and branch divergence. Check terminal behavior in a PTY. Require independent platform runs, live adapters, resource measurements and sustained tests before release.
