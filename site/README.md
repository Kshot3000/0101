# Website

The 0101 website: plain HTML, CSS and JavaScript with no build step. Open `index.html` at the top of the repository in a browser to see it. It sits there so that GitHub Pages, which publishes `main`, serves it as the front page.

- `../index.html` holds the text. Its claims come from [the design](../docs/DESIGN.md), so update both together.
- `site.js` draws the opening scene and the diagrams. The roadmap section reads `docs/ROADMAP.md` from `main` when the page loads, and falls back to a dated copy in the script.
- `style.css` holds the colors and layout.

The line with a small square at the end of each section says what is built so far. Unlike the roadmap section, those lines are fixed text, so change them when a piece is finished.
