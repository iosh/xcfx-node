import { defineConfig } from "vocs/config";

export default defineConfig({
  title: "xcfx-node",
  description: "A Conflux development node and embeddable runtime for Node.js.",
  renderStrategy: "full-static",
  basePath: process.env.DOCS_BASE_PATH ?? "/",
  head: {
    meta: {
      ogImage: false,
      twitterImage: false,
    },
  },
  topNav: [
    { text: "Home", link: "/", match: (path) => path === "/" },
    { text: "Documentation", link: "/docs", match: "/docs" },
  ],
  sidebar: {
    "/docs": [{ text: "Hello World", link: "/docs" }],
  },
  socials: [{ icon: "github", link: "https://github.com/iosh/xcfx-node" }],
});
