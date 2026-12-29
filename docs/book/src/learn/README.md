# A tour of Rask

Each step is one short file that teaches one thing. It says what problem the
idea solves, shows it working, then leaves a function for you to write with
only that idea and the ones before it. The tests at the bottom tell you when
you're done.

On this site, each page is a step, and its code can be edited and run in
place. In a clone of the repository the steps are the `.rk` files in
`docs/book/src/learn/`. With `rask` installed ([Install it](../getting-started/installation.md)
says how), open a step in your editor and run its tests from that directory:

```bash
rask test 02-functions.rk
```

Until you've done the step they fail, and that's the point. A step that
says it doesn't compile yet is meant to be read through the compiler's
error. Without a C compiler, add `--interp` to any command to run it on the
interpreter instead.

If you're stuck, `solutions/` has an answer for every step.

## The steps

1. Hello
2. Functions
3. Names and strings
4. Names that change
5. if and else
6. while
7. for
8. Vec
9. Walking a Vec
10. Structs
11. Methods
12. Enums and match
13. Enums that carry data
14. Optionals
15. Map
16. Errors are values
17. try and catch
18. Changing what you're given
19. Giving a value away
20. Copying on purpose
21. Changing an item in a Vec
22. Closures
23. Chains
24. Working with text
25. Generic functions
26. Interfaces
27. Cleanup that always runs
28. Things that must be finished
29. Racks and links
30. Values that hold themselves
31. Tasks and channels
32. Waiting on more than one channel
33. Shared state
34. Work done while compiling
35. Splitting a program into files
