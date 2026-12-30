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
8. loop, break and continue
9. Vec
10. Walking a Vec
11. Structs
12. Methods
13. Enums and match
14. Enums that carry data
15. Optionals
16. Map
17. Errors are values
18. try and catch
19. Changing what you're given
20. Giving a value away
21. Copying on purpose
22. Changing an item in a Vec
23. Closures
24. Chains
25. Working with text
26. Generic functions
27. Interfaces
28. Cleanup that always runs
29. Things that must be finished
30. Racks and links
31. Values that hold themselves
32. Tasks and channels
33. Waiting on more than one channel
34. Shared state
35. Work done while compiling
36. Splitting a program into files
37. Calling C
