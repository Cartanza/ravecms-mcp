# RaveCMS MCP Server

A Model Context Protocol (MCP) server for interacting with RaveCMS (a Rust-based Ghost implementation).

This server allows AI models to manage content on a RaveCMS/Ghost instance by providing tools for listing, retrieving, creating, updating, and deleting posts and pages.

## Features

- **Post Management**: List posts (with filtering), get single posts, create new posts, update existing posts, and delete posts.
- **Page Management**: List pages, get single pages, create new pages, update existing pages, and delete pages.
- **Secure Authentication**: Uses Ghost Admin API Keys and JWT for secure communication.
- **Standard Protocol**: Implements the MCP specification for easy integration with MCP-compatible clients.

## Getting Started

### Prerequisites

- Rust (latest stable)
- A running RaveCMS or Ghost instance
- A Ghost Admin API Key

### Configuration

1. Copy the example environment file:
   ```bash
   cp .env.example .env
   ```
2. Edit `.env` and set your Ghost instance URL and Admin API Key:
   ```env
   GHOST_API_URL=https://your-site.com
   GHOST_ADMIN_API_KEY=your_admin_api_key_here
   ```

### Installation

Build the project using Cargo:

```bash
cargo build --release
```

## Usage

The server communicates over standard input/output (stdio). You can integrate it with MCP clients like Claude Desktop.

### Available Tools

- `list_posts`: List all posts (params: `limit`, `offset`, `status`)
- `get_post`: Get a single post (params: `id` or `slug`)
- `create_post`: Create a new post (params: `title`, `html`, `status`, etc.)
- `update_post`: Update an existing post (params: `id`, `title`, `html`, etc.)
- `delete_post`: Delete a post (params: `id`)
- `list_pages`: List all pages (params: `limit`, `offset`, `status`)
- `get_page`: Get a single page (params: `id` or `slug`)
- `create_page`: Create a new page (params: `title`, `html`, `status`)
- `update_page`: Update an existing page (params: `id`, `title`, `html`, `status`)
- `delete_page`: Delete a page (params: `id`)

### Testing Manually

You can test the server by piping JSON-RPC messages into the binary:

```bash
printf '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}\n{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_posts","arguments":{"limit":1}}}\n' | ./target/release/ravecms-mcp
```

## License

This project is licensed under the [MIT License](LICENSE.md).
