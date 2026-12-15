// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import { createRoot } from 'react-dom/client';
import { PanelPreview } from './PanelPreview';
import './preview.css';

createRoot(document.getElementById('root')!).render(<PanelPreview/>);
