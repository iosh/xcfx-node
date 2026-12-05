import { defineConfig } from "vocs/config";

export default defineConfig({
  title: "xcfx-node",
  description:
    "Run a local Conflux node natively in Node.js — in-process or via CLI.",
  renderStrategy: "full-static",
  basePath: process.env.DOCS_BASE_PATH ?? "/",
  codeHighlight: {
    shellPrompt: {
      promptChars: ["$"],
    },
  },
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
    "/docs": [
      {
        text: "Getting Started",
        items: [
          { text: "Quickstart", link: "/docs" },
          { text: "How It Works", link: "/docs/how-it-works" },
        ],
      },
    ],
  },
  socials: [{ icon: "github", link: "https://github.com/iosh/xcfx-node" }],
});
