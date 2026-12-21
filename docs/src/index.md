# Rust Glancer

Rust Glancer is a Rust language server optimized for low idle RAM usage and
~instant editor restarts.

The idea is quite simple. Say, you've opened a project, spent a couple of hours working
on it, closed the editor and opened it again. How much of the work the LSP has done in
these two hours do we actually have to redo?

Rust Glancer stores the results of analysis on the filesystem. When you open the project,
we check which results we can reuse. And even if we can reuse pretty much everything,
we don't have to load all of it into RAM.

For example, during indexing we figure out which functions exist and where. We'll figure
out what type a local variable in one of these functions has when somebody actually
asks about it, e.g. when you hover over it.

Each Cargo workspace gets its own engine, and we only start it when you open a file
there. So if you have 10 projects in one VS Code workspace and only open files in one
of them, we don't start engines for the other 9.

I'm using Rust Glancer to build Rust Glancer (and for other projects I'm working
on). And oh boy do I enjoy this <100 MB idle RAM usage.

You're very welcome to [install Rust Glancer](usage/INSTALL.md) and try it out.
Hope you'll like it!
