import React from 'react';
import ReactDOM from 'react-dom/client';
import './styles.css';

const root = ReactDOM.createRoot(document.getElementById('root')!);
if (new URLSearchParams(location.search).has('login-toolbar')) {
  const { BrowserToolbar } = await import('./BrowserToolbar');
  root.render(<React.StrictMode><BrowserToolbar /></React.StrictMode>);
} else {
  const { App, AppProvider } = await import('./App');
  root.render(<React.StrictMode><AppProvider><App /></AppProvider></React.StrictMode>);
}
