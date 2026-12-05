// @ts-check
import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';
import starlightLlmsTxt from 'starlight-llms-txt';

// https://astro.build/config
export default defineConfig({
	site: 'https://extraspace.zcx.app',
	integrations: [
		starlight({
			plugins: [starlightLlmsTxt()],
			title: 'Extraspace',
			description: '将 Android 平板变成 GNOME Wayland 的真正第二块显示器 — 原生多点触控与摄像头映射',
			logo: {
				src: './src/assets/logo.svg',
				alt: 'Extraspace',
			},
			favicon: '/favicon.svg',
			defaultLocale: 'root',
			locales: {
				root: {
					label: '简体中文',
					lang: 'zh-CN',
				},
				en: {
					label: 'English',
					lang: 'en',
				},
			},
			customCss: ['./src/styles/custom.css'],
			social: [
				{
					icon: 'github',
					label: 'GitHub',
					href: 'https://github.com/zjhcx/extraspace',
				},
			],
			editLink: {
				baseUrl: 'https://github.com/zjhcx/extraspace/edit/main/web/',
			},
			sidebar: [
				{
					label: '使用指南',
					translations: { en: 'Guides' },
					items: [
						{
							label: '快速上手',
							translations: { en: 'Getting Started' },
							slug: 'guides/getting-started',
						},
						{
							label: '功能与设置',
							translations: { en: 'Usage & Settings' },
							slug: 'guides/usage',
						},
						{
							label: '常见问题排查',
							translations: { en: 'Troubleshooting' },
							slug: 'guides/troubleshooting',
						},
					],
				},
				{
					label: '架构与原理',
					translations: { en: 'Architecture' },
					items: [
						{
							label: '工作原理',
							translations: { en: 'How It Works' },
							slug: 'architecture/overview',
						},
						{
							label: '工程实践与踩坑记录',
							translations: { en: 'Engineering Notes' },
							slug: 'architecture/engineering-notes',
						},
					],
				},
				{
					label: '参考与开发',
					translations: { en: 'Reference & Development' },
					items: [
						{
							label: '通信协议参考',
							translations: { en: 'Wire Protocol' },
							slug: 'reference/protocol',
						},
						{
							label: '开发与贡献指南',
							translations: { en: 'Development & Contributing' },
							slug: 'reference/development',
						},
					],
				},
			],
		}),
	],
});
