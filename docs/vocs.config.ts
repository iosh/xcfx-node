import { defineConfig } from "vocs/config";

export default defineConfig({
  title: "xcfx-node",
  description:
    "Run a local Conflux node natively in Node.js — in-process or via CLI.",
  iconUrl: "/icon.svg",
  editLink: {
    link: "https://github.com/iosh/xcfx-node/edit/main/docs/src/pages/:path",
    text: "Edit on GitHub",
  },
  renderStrategy: "partial-static",
  basePath: process.env.DOCS_BASE_PATH ?? "/",
  baseUrl: process.env.DOCS_BASE_URL,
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
      {
        text: "Guides",
        items: [
          { text: "Accounts & Impersonation", link: "/docs/guides/accounts" },
          { text: "Mining & Time", link: "/docs/guides/mining-and-time" },
          { text: "Forking", link: "/docs/guides/forking" },
          {
            text: "State & Snapshots",
            link: "/docs/guides/state-and-snapshots",
          },
          {
            text: "Reorgs & Graph Controls",
            link: "/docs/guides/reorgs-and-graph",
          },
          {
            text: "Subscriptions & Filters",
            link: "/docs/guides/subscriptions-and-filters",
          },
        ],
      },
      {
        text: "Reference",
        items: [
          { text: "Node & Configuration", link: "/docs/reference/node" },
          {
            text: "Provider, Listener & Errors",
            link: "/docs/reference/provider-and-listener",
          },
          { text: "CLI", link: "/docs/reference/cli" },
          { text: "Development RPC", link: "/docs/reference/dev-rpc" },
          { text: "Core Space RPC", link: "/docs/reference/core-rpc" },
          { text: "eSpace RPC", link: "/docs/reference/espace-rpc" },
        ],
      },
    ],
  },
  socials: [{ icon: "github", link: "https://github.com/iosh/xcfx-node" }],
});
