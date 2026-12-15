import { Container, Spacer, Text } from '@earendil-works/pi-tui';
import chalk from 'chalk';

import type { ColorPalette } from '../../theme/colors';
import { sanitizeTerminalText } from '../../utils/render-text';

export class StatusMessageComponent extends Container {
  constructor(content: string, colors: ColorPalette, color?: string) {
    super();
    const safe = sanitizeTerminalText(content);
    const text = color === undefined ? chalk.hex(colors.textDim)(safe) : chalk.hex(color)(safe);
    this.addChild(new Text(`  ${text}`, 0, 0));
  }
}

export class NoticeMessageComponent extends Container {
  constructor(title: string, detail: string | undefined, colors: ColorPalette) {
    super();
    const safeTitle = sanitizeTerminalText(title);
    this.addChild(new Spacer(1));
    this.addChild(new Text(`  ${chalk.hex(colors.textStrong)(safeTitle)}`, 0, 0));
    if (detail !== undefined && detail.length > 0) {
      const safeDetail = sanitizeTerminalText(detail);
      this.addChild(new Text(`  ${chalk.hex(colors.textDim)(safeDetail)}`, 0, 0));
    }
  }
}
