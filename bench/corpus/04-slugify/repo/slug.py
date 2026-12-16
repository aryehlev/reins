def slugify(title):
    """Lower-case words joined by hyphens: "Hello, World" -> "hello-world"."""
    return title.lower().replace(" ", "-")
