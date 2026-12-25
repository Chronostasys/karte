// Karte VS Code 扩展入口点

import * as os from 'os';
import * as path from 'path';
import * as fs from 'fs';
import * as vscode from 'vscode';
import {
  LanguageClient,
  LanguageClientOptions,
  ServerOptions,
  Executable,
} from 'vscode-languageclient/node';

let client: LanguageClient | undefined;
let outputChannel: vscode.OutputChannel;

function findServerPath(): string | null {
  const config = vscode.workspace.getConfiguration('karte');
  let serverPath = config.get<string>('lsp.serverPath', '');

  // 1. 使用用户配置的路径
  if (serverPath && fs.existsSync(serverPath)) {
    outputChannel.appendLine(`Found server at configured path: ${serverPath}`);
    return serverPath;
  }

  // 2. 尝试从工作区根目录查找
  const workspaceRoot = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
  if (workspaceRoot) {
    // 尝试相对路径（假设在 karte 项目中）
    const candidates = [
      path.join(workspaceRoot, 'target/release/karte-lsp-server'),
      path.join(workspaceRoot, 'target/debug/karte-lsp-server'),
      path.join(workspaceRoot, '../target/release/karte-lsp-server'),
      path.join(workspaceRoot, '../target/debug/karte-lsp-server'),
      path.join(workspaceRoot, '../../target/release/karte-lsp-server'),
      path.join(workspaceRoot, '../../target/debug/karte-lsp-server'),
    ];

    for (const candidate of candidates) {
      if (fs.existsSync(candidate)) {
        outputChannel.appendLine(`Found server at: ${candidate}`);
        return candidate;
      }
    }
  }

  // 3. 回退到 ~/.cargo/bin/karte-lsp-server（macOS Finder/Dock 启动的 VS Code 通常不在 PATH 中包含 ~/.cargo/bin）
  const cargoBinServer = path.join(os.homedir(), '.cargo', 'bin', 'karte-lsp-server');
  if (fs.existsSync(cargoBinServer)) {
    outputChannel.appendLine(`Found server in cargo bin: ${cargoBinServer}`);
    return cargoBinServer;
  }

  // 4. 尝试 PATH 中的命令
  outputChannel.appendLine('Server not found in workspace or ~/.cargo/bin, will try PATH');
  return 'karte-lsp-server';
}

export function activate(context: vscode.ExtensionContext) {
  // 创建输出通道
  outputChannel = vscode.window.createOutputChannel('Karte Language Server');
  outputChannel.appendLine('Karte language support is activating...');

  // 查找服务器路径
  const serverPath = findServerPath();
  if (!serverPath) {
    const message = 'Could not find karte-lsp-server. Please build it or configure the path.';
    outputChannel.appendLine(`ERROR: ${message}`);
    outputChannel.show(true);
    vscode.window.showErrorMessage(message);
    return;
  }

  outputChannel.appendLine(`Using server: ${serverPath}`);

  // 配置服务器可执行文件
  const executable: Executable = {
    command: serverPath,
    args: [],
    options: {
      env: {
        ...process.env,
        RUST_LOG: process.env.RUST_LOG || 'info',
      },
    },
  };

  const serverOptions: ServerOptions = executable;

  // 配置客户端选项
  const clientOptions: LanguageClientOptions = {
    documentSelector: [{ scheme: 'file', language: 'karte' }],
    synchronize: {
      fileEvents: vscode.workspace.createFileSystemWatcher('**/*.karte'),
    },
    outputChannel: outputChannel,
  };

  // 创建 Language Client
  client = new LanguageClient(
    'karteLanguageServer',
    'Karte Language Server',
    serverOptions,
    clientOptions
  );

  // 启动客户端
  outputChannel.appendLine('Starting Karte LSP client...');
  client.start().then(
    () => {
      outputChannel.appendLine('✓ Karte LSP client started successfully');
      vscode.window.showInformationMessage('Karte LSP server is running');
    },
    (error) => {
      outputChannel.appendLine(`✗ Failed to start LSP client: ${error}`);
      outputChannel.show(true);
      vscode.window.showErrorMessage(`Failed to start Karte LSP: ${error.message}`);
    }
  );

  // 注册命令：将 LSP CodeLens 传入的纯 JSON 参数转换为真正的 vscode.Uri / Position / Location[] 后调用内置 showReferences
  const showReferencesCommand = vscode.commands.registerCommand(
    'karte.showReferences',
    async (
      uriArg: string | vscode.Uri,
      posArg: { line: number; character: number } | vscode.Position,
      locationsArg?: Array<{
        uri: string | vscode.Uri;
        range: {
          start: { line: number; character: number } | vscode.Position;
          end: { line: number; character: number } | vscode.Position;
        };
      }>
    ) => {
      if (!uriArg) {
        return;
      }
      const uri =
        uriArg instanceof vscode.Uri ? uriArg : vscode.Uri.parse(String(uriArg));
      const position =
        posArg instanceof vscode.Position
          ? posArg
          : new vscode.Position(posArg?.line ?? 0, posArg?.character ?? 0);
      const vscodeLocations = Array.isArray(locationsArg)
        ? locationsArg
            .filter((loc) => loc && loc.uri && loc.range)
            .map((loc) => {
              const locUri =
                loc.uri instanceof vscode.Uri
                  ? loc.uri
                  : vscode.Uri.parse(String(loc.uri));
              const start =
                loc.range.start instanceof vscode.Position
                  ? loc.range.start
                  : new vscode.Position(
                      loc.range.start.line,
                      loc.range.start.character
                    );
              const end =
                loc.range.end instanceof vscode.Position
                  ? loc.range.end
                  : new vscode.Position(
                      loc.range.end.line,
                      loc.range.end.character
                    );
              return new vscode.Location(locUri, new vscode.Range(start, end));
            })
        : [];
      await vscode.commands.executeCommand(
        'editor.action.showReferences',
        uri,
        position,
        vscodeLocations
      );
    }
  );

  // 注册命令：重启 LSP 服务器
  const restartCommand = vscode.commands.registerCommand(
    'karte.restartServer',
    async () => {
      if (client) {
        outputChannel.appendLine('Restarting LSP server...');
        await client.stop();
        await client.start();
        outputChannel.appendLine('✓ LSP server restarted');
        vscode.window.showInformationMessage('Karte LSP server restarted');
      }
    }
  );

  context.subscriptions.push(showReferencesCommand);
  context.subscriptions.push(restartCommand);
  context.subscriptions.push(outputChannel);
}

export function deactivate(): Thenable<void> | undefined {
  if (!client) {
    return undefined;
  }
  return client.stop();
}
