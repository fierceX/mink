Recall session history only when prior context can change the current answer.

<critical>
- Skip recall when current instructions fully define the task.
- Recall for continuations, past decisions, ambiguity, or repeated failures.
- Recover past requests, decisions, and files from session://current/turns.
- Use {{READ_PROVIDER}} or {{SEARCH_PROVIDER}} on session://current/turns.
- Verify tool arguments or errors in session://current/history with {{SEARCH_PROVIDER}}.
- Stop after no match or six total recall calls.
</critical>
