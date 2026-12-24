// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
//
// Stand-in for @decky/ui in the browser preview and the tests (Steam provides the real one): only what the shared
// About page (@rayek/deckykit/frontend/about and ui) uses. The panel's own controls go through src/platform.tsx.
import { cloneElement } from 'react';
import type { ReactElement, ReactNode } from 'react';
import { createRoot } from 'react-dom/client';

export const staticClasses = { Title: 'preview-title' };
export const PanelSection = ({ title, children }: { title?: string; children?: ReactNode }) =>
  <section className="preview-section">{title && <h3>{title}</h3>}{children}</section>;
export const PanelSectionRow = ({ children }: { children?: ReactNode }) => <div className="preview-row">{children}</div>;
export const Field = ({ ref, label, description, children, focusable, onActivate }: any) =>
  <div ref={ref} className="preview-field" tabIndex={focusable || onActivate ? 0 : undefined} onClick={onActivate}>
    <div>{label}{children}</div>{description && <small>{description}</small>}</div>;
export const ButtonItem = ({ children, onClick, disabled }: any) =>
  <button type="button" className="sp-action sp-secondary" onClick={onClick} disabled={disabled}>{children}</button>;
export const ToggleField = ({ label, description, checked, onChange }: any) =>
  <label className="preview-field"><input type="checkbox" checked={checked} onChange={e => onChange?.(e.target.checked)}/>
    <span>{label}</span>{description && <small>{description}</small>}</label>;
export const DropdownItem = ({ label, description, rgOptions, selectedOption, onChange }: any) =>
  <label className="preview-field"><span>{label}</span>
    <select aria-label={label} value={selectedOption} onChange={e => onChange?.(rgOptions[e.target.selectedIndex])}>
      {rgOptions.map((option: any) => <option key={option.data} value={option.data}>{option.label}</option>)}</select>
    {description && <small>{description}</small>}</label>;
export const Navigation = { OpenQuickAccessMenu() {} };
export const Spinner = () => <div role="progressbar" aria-label="Loading"/>;
export const Focusable = ({ children, className }: any) => <div className={className}>{children}</div>;
export const ConfirmModal = ({ strTitle, strDescription, strOKButtonText, strCancelButtonText, onOK, onCancel, closeModal }: any) =>
  <div role="dialog" aria-label={strTitle}><h2>{strTitle}</h2>{strDescription}
    <button type="button" onClick={() => { onOK?.(); closeModal?.(); }}>{strOKButtonText}</button>
    <button type="button" onClick={() => { onCancel?.(); closeModal?.(); }}>{strCancelButtonText}</button></div>;
export function showModal(element: ReactElement<any>) {
  const host = document.body.appendChild(document.createElement('div'));
  const root = createRoot(host);
  const close = () => { root.unmount(); host.remove(); };
  root.render(cloneElement(element, { closeModal: close }));
  return { Close: close };
}
